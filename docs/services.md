# PlexSpaces Services Reference

This document provides detailed documentation for all PlexSpaces gRPC services and APIs.

## Table of Contents

1. [Overview](#overview)
2. [Built-in and custom components (facets)](#built-in-and-custom-components-facets)
3. [Service links and outbound HTTP](#service-links-and-outbound-http)
4. [Unified discovery with ObjectRegistry](#unified-discovery-with-objectregistry)
5. [Core Services](#core-services)
   - [ActorService](#actorservice)
   - [NodeService](#nodeservice)
   - [ApplicationService](#applicationservice)
   - [SystemService](#systemservice-information-health-probes-and-metrics)
   - [UserService](#userservice)
   - [TracingControlService](#tracingcontrolservice)
   - [LifecycleEventChannel](#lifecycleeventchannel)
6. [Coordination Services](#coordination-services)
   - [TupleSpaceService](#tuplespaceservice)
   - [ProcessGroupService](#processgroupservice)
   - [ChannelService](#channelservice)
7. [Workflow Services](#workflow-services)
   - [WorkflowService](#workflowservice) (implemented, not mounted on a node)
   - [JournalService](#journalservice)
   - [TimerService](#timerservice)
8. [Infrastructure Services](#infrastructure-services)
   - [BlobService](#blobservice)
   - [KeyValueService](#keyvalueservice)
   - [ObjectRegistry](#objectregistry)
9. [Operational Services](#operational-services)
   - [MetricsService](#metricsservice)
   - [DashboardService](#dashboardservice)
   - [SchedulingService](#schedulingservice)
   - [Security configuration messages](#security-configuration-messages)
10. [Runtime Services](#runtime-services)
   - [WasmRuntimeService](#wasmruntimeservice)
   - [FirecrackerVmService](#firecrackervmservice)
   - [PoolService](#poolservice)
11. [API Access](#api-access)

---

## Overview

PlexSpaces exposes remote functionality through gRPC services, with optional REST/HTTP gateway support via grpc-gateway annotations. The service layer is intentionally thin: framework behavior lives in the core crates and services translate HTTP/gRPC requests into calls on those shared implementations. All services follow these principles:

- **Proto-First Design**: All contracts defined in Protocol Buffers
- **Tenant Isolation**: All operations require `RequestContext` with tenant/namespace
- **Observability**: Built-in metrics, tracing, and health checks
- **Security**: mTLS support with configurable authentication
- **Thin Controllers**: gRPC/HTTP layers orchestrate request handling and delegate business behavior to the framework crates and ServiceLocator-registered services

**Application deploy** validates `ApplicationSpec.required_service_links` against the node `RuntimeConfig.service_links` catalog. Optional `publish_to_registry` registers link metadata as `ObjectTypeService` for discovery. Full configuration, examples, and the unified model with facets are covered in [Built-in and custom components (facets)](#built-in-and-custom-components-facets), [Service links and outbound HTTP](#service-links-and-outbound-http), and [Unified discovery with ObjectRegistry](#unified-discovery-with-objectregistry) below.

### Service Architecture

```mermaid
graph TB
    subgraph Clients["Clients"]
        CLI["CLI"]
        Dashboard["Dashboard"]
        SDK["SDK / Local Decorators"]
        REST["REST/HTTP"]
    end
    
    subgraph Gateway["API Gateway"]
        gRPC["gRPC Server"]
        HTTP["HTTP Gateway"]
    end
    
    subgraph Core["Core Services"]
        Actor["ActorService"]
        Node["NodeService"]
        App["ApplicationService"]
    end
    
    subgraph Coordination["Coordination"]
        TS["TupleSpaceService"]
        PG["ProcessGroupService"]
        Ch["ChannelService"]
    end
    
    subgraph Workflow["Workflow"]
        WF["WorkflowService"]
        Journal["JournalService"]
        Timer["TimerService"]
    end
    
    subgraph Infrastructure["Infrastructure"]
        Blob["BlobService"]
        KV["KeyValueService"]
        OR["ObjectRegistry"]
    end
    
    CLI --> gRPC
    Dashboard --> HTTP
    SDK --> Core
    REST --> HTTP
    
    HTTP --> gRPC
    gRPC --> Core
    gRPC --> Coordination
    gRPC --> Workflow
    gRPC --> Infrastructure
    
    style Clients fill:#3b82f6,stroke:#60a5fa,stroke-width:2px,color:#fff
    style Gateway fill:#10b981,stroke:#34d399,stroke-width:2px,color:#000
    style Core fill:#7c3aed,stroke:#a78bfa,stroke-width:2px,color:#fff
    style Coordination fill:#ea580c,stroke:#fb923c,stroke-width:2px,color:#fff
    style Workflow fill:#dc2626,stroke:#ef4444,stroke-width:2px,color:#fff
    style Infrastructure fill:#0891b2,stroke:#22d3ee,stroke-width:2px,color:#000
```

---

## Built-in and custom components (facets)

In PlexSpaces, **components** attached to actors are **facets**: pluggable behavior (timers, durability, virtual-actor pooling, logging, custom factories) composed at spawn or from `app-config.toml`. There is **one** registration path for facet types—the node **`FacetRegistry`**—not a parallel “component registry.”

### Built-in facet types (node startup)

The node registers factories such as:

| Facet type string | Role |
|-------------------|------|
| `timer` | Delayed `send_after` / timer facet |
| `reminder` | Recurring reminders |
| `durability` | Journaling / checkpoints |
| `virtual_actor` | Idle timeout, pool size, activation strategy |
| `logging` | Structured logging facet |
| `metrics` | Metrics facet |
| `locks` | Lock facet |
| `registry` | Registry facet |
| `process_group` | Process group facet |
| `keyvalue` | Key-value facet |
| `http_client` | Outbound HTTP facet |
| `event_emitter` | Event emitter facet |
| `schema_validation` | Message schema validation |
| `execution_trace` | Execution trace export |

Registration happens during `ServiceLocator` / node bootstrap (see `crates/services/src/service_locator/` and `plexspaces_facet::FacetRegistry`). WASM and native apps **only reference** these names in configuration; they do not register builtins at runtime.

### Declaring facets on actors (`app-config.toml`)

Each child actor under `[supervisor]` lists facets with `type` (must match a registered factory), `priority`, and optional `config`:

```toml
[[supervisor.children]]
id = "worker"
behavior_kind = "GenServer"
facets = [
  { type = "virtual_actor", priority = 100, config = { idle_timeout = "10m", activation_strategy = "lazy" } },
  { type = "timer", priority = 80, config = {} },
  { type = "durability", priority = 90, config = { checkpoint_interval = 100 } },
]
```

### Custom facet factories

To add a **custom** component:

1. Implement `FacetFactory` in Rust (`plexspaces_facet` crate) for your behavior.
2. Register it on the node’s `FacetRegistry` under a unique type name at startup (same integration layer as built-ins).
3. Use `type = "your_type"` in `app-config.toml` or equivalent proto `FacetConfig`.

Custom facets follow the same lifecycle and supervision rules as built-ins; the difference is only **who registered the factory**.

### Examples (by language)

| Language | Example path | What it shows |
|----------|--------------|----------------|
| Rust WASM | `examples/rust/apps/calculator/` | GenServer WASM, `virtual_actor`, `durability`, WIT embed |
| Rust WASM | `examples/rust/apps/abstractions/` | Multiple child specs, timer, reminder, workflow/event patterns, KV / tuple space / blob / process groups |
| Python WASM | `examples/python/apps/calculator/` | SDK decorators, same facet model in `app-config.toml` |
| TypeScript WASM | `examples/typescript/apps/bank_account/` | Durable actor, WIT / jco pipeline |
| Go WASM | `examples/go/apps/abstractions/` | GenServer / workflow / event actors, host surface parity |

**Service links + weather actor examples:** `examples/{rust,python,typescript,go}/apps/weather_actor/` demonstrate end-to-end outbound HTTP service links with KV caching. See [examples/README.md](../examples/README.md).

### WASM host “services” vs facets

Polyglot actors call **host functions** defined in the `host-*.wit` interfaces of `wit/plexspaces-actor/` (imported by `actor-world` in `world.wit`). Those calls are implemented on the node using `ServiceLocator` (KV, tuple space, locks, blob, messaging, shard groups, etc.). That is the **supported** way to reach framework services from a guest—**not** ad-hoc HTTP clients inside the SDK that duplicate node policy. See [Polyglot WASM development](polyglot.md).

---

## Service links and outbound HTTP

**Service links** map a logical name (for example `payments-api`) to an external **HTTP** origin, optional auth via **environment variable** names, and shared **resilience** policy (connect/request timeouts, retries with jitter, circuit breaker). They are declared in **`RuntimeConfig`** and can be **required** per application in **`ApplicationSpec`**.

### Protocol buffers

| Artifact | Location |
|----------|----------|
| `ServiceLinkConfig`, `ClientTransportPolicy` (timeouts, `RetryPolicy`, circuit breaker, `max_redirects`), `OutboundTransport` | `proto/plexspaces/v1/node/outbound.proto` |
| `RuntimeConfig.service_links`, `default_outbound_client_policy`, `outbound_policy_templates` | `proto/plexspaces/v1/node/release.proto` |
| `ApplicationServiceLinkRequirement`, `ApplicationSpec.required_service_links` | `proto/plexspaces/v1/application/application.proto` |

`ObjectRegistration.grpc_address` is the **primary URI** for the endpoint (HTTP(S) base URL today; gRPC transport enum exists for future channel support).

### Operator configuration (`release.yaml`)

The node loads release YAML (`crates/node/src/config`); link entries map to `RuntimeConfig.service_links`:

```yaml
runtime:
  service_links:
    - name: httpbin-echo
      transport: HTTP        # HTTP | GRPC | CHANNEL
      base_url: "https://httpbin.org"
      publish_to_registry: false
      # Optional: only these tenants' applications may declare and use the link.
      # Empty or absent means every tenant.
      allowed_tenants: [acme]

applications:
  - name: my-app
    # ... other required application fields ...
    required_service_links:
      - link_name: httpbin-echo
        # optional: policy_template: fast
```

A working example is in [`release.yaml`](../release.yaml) (`weather-api` link).

### Deploy-time validation

When `ApplicationSpec.required_service_links` is non-empty, deploy merges the app spec with the node’s `RuntimeConfig` and runs `plexspaces_http_client::validate_application_service_links(runtime, tenant_id, required)`: each `link_name` must exist in `service_links`, the application's tenant must be allowed by the link's `allowed_tenants` (empty list = every tenant), and any `policy_template` must exist in `outbound_policy_templates`. A failure is `FAILED_PRECONDITION`.

The declaration is also the **access rule**: a WASM actor's `host-http.http-fetch(link-name, ...)` is refused for any link its application did not declare (and for every link when none is declared). Links are node-wide and carry the operator's credentials, so an application must not be able to use another's. In an `app-config.toml` / `application-spec.toml` the declaration is a top-level `[[required_service_links]]` table with `link_name` (and optional `policy_template`; `name` is not accepted in place of `link_name`); in release YAML it is `required_service_links:` under the application, as above. An `app-config.toml` that does not parse (including a malformed `[[required_service_links]]`) is rejected with `400` by HTTP deploy rather than replaced by the default spec.

`allowed_tenants` is enforced a second time on every `http-fetch` call, with the tenant the application runs under (`OutboundHttpClient::link_allows_tenant`; native actors get the same check from `HttpClientFacet`), so restricting a link also cuts off applications that were deployed before the restriction. See [Security](security.md#wasm-guests-scope-sender-and-outbound-http) for the request validation the client applies (headers, paths, redirects, timeouts, circuit breaker) and the [`plexspaces-http-client` README](../crates/http-client/README.md).

### Runtime implementation (Rust)

| Layer | Responsibility |
|-------|----------------|
| `plexspaces_actor::OutboundHttpClient` | Trait, request/response types, errors |
| `plexspaces_http_client::ResilientOutboundHttpClient` | reqwest, retries (idempotent methods by default), per-link circuit breaker, metrics, tracing |
| `ServiceLocator` | Register / lookup outbound client after `RuntimeConfig` is loaded |

Secrets must **not** be inlined in proto: use `api_key_env_var`, `bearer_token_env_var`, and optional `api_key_header_name` only. An unset variable stops the node at startup unless the link sets `optional_credential: true`, in which case calls on that link fail until it is set.

### ServiceLinkService — runtime management

**Proto**: `proto/plexspaces/v1/node/outbound.proto`
**Implementation**: `crates/services/src/service_link_service.rs`

`ServiceLinkService` manages service links at runtime without restarting the node. Links in `RuntimeConfig.service_links` are registered at startup; this service adds, replaces, removes, and queries them dynamically. Each mutating call rebuilds and re-registers the `ResilientOutboundHttpClient` in `ServiceLocator`.

#### RPCs

| Method | HTTP | Description |
|--------|------|-------------|
| `AddServiceLink` | `POST /v1/service-links` | Add or replace a named link; rebuilds OutboundHttpClient |
| `RemoveServiceLink` | `DELETE /v1/service-links/{name}` | Remove link by name; rebuilds OutboundHttpClient |
| `GetServiceLink` | `GET /v1/service-links/{name}` | Retrieve a single link by name |
| `ListServiceLinks` | `GET /v1/service-links` | Paginated list of all registered links |

Access: `AddServiceLink` and `RemoveServiceLink` are system-only (no user token is admitted, so they are usable only on a node without authentication); `GetServiceLink` and `ListServiceLinks` are tenant-admin and return the allow-listed view of a link ([Security](security.md#namespace-authorization)). The `grpcurl` example below therefore needs a node with authentication off.

`AddServiceLink` refuses a name over 255 bytes or a base URL over 2048 (`INVALID_ARGUMENT`) and a new name when the node holds 1000 links (`RESOURCE_EXHAUSTED`); replacing an existing link is always allowed, and links seeded from `RuntimeConfig` count (a config over 1000 accepts replacements only). Add and remove are serialized by one lock held until the client rebuild ends.

The proto contract of `ServiceLinkConfig.base_url` states the same rule (scheme http, https, grpc or grpcs; no userinfo, query or fragment), and `plexspaces_common::service_link_url` is the one parser behind every door. A link's `base_url` holds an origin and a path, never a secret: a userinfo (`user:password@`), a query or a fragment is refused with `InvalidArgument` by `AddServiceLink` and stops the node's configuration load. The rule parses the value with the same URL parser as the outbound HTTP client (so forms such as `https:/u:p@h` and `https:\\u:p@h` are caught), requires the scheme http, https, grpc or grpcs and a host, and stores the URL in its **canonical form** (trimmed, then rebuilt from the parsed parts: lower-case scheme and host, no default port, no trailing slash on a bare origin), at `AddServiceLink` and at configuration load, so the string readers see and the client dials is the one that was judged and readers need no second validation. Rejected alternative: storing the text as given and normalising it on each read. The userinfo and query are refused, not silently stripped, on entry (the operator would believe the credential is sent and requests would go out without it) and are stripped from the view a reader below the system scope gets, because tenant admins see the `base_url` (they need it to declare `required_service_links`). The rule uses the same parser as the client because a hand-written textual check disagrees with the parser on some forms, and what the client would connect to must be what the rule judged. `ListServiceLinks` follows the common page rule (an unset or zero `page_size` is 100, above 1000 is capped, a negative one is `InvalidArgument`; see detailed-design.md "Page size"). A secret placed inside the PATH cannot be told from a path and is not detected: `base_url` is documented as holding no secret at all. Credentials belong in `default_headers` or the `*_env_var` fields. Every reader below the system scope (`GetServiceLink`, `ListServiceLinks` and the dashboard) sees a link only as its **allow-listed view**: `name`, `transport`, `base_url` (with any userinfo and query stripped), `publish_to_registry`, `policy_template` and `allowed_tenants` reduced to the caller's own tenant (empty stays empty); a link the caller's tenant may not use reads as absent. The system scope and a node without authentication see the stored link. The dashboard reads only the live catalog.

#### Example

```bash
# Add a new service link at runtime
grpcurl -plaintext -d '{"link":{"name":"weather-api","transport":"OUTBOUND_TRANSPORT_HTTP","base_url":"https://api.open-meteo.com"}}' \
    localhost:8091 plexspaces.node.v1.ServiceLinkService/AddServiceLink

# List registered service links
grpcurl -plaintext localhost:8091 plexspaces.node.v1.ServiceLinkService/ListServiceLinks
```

### WASM actor host function

WASM actors call outbound HTTP via the `http-fetch` host function defined in `wit/plexspaces-actor/host-http.wit`:

```wit
// Execute outbound HTTP request via named service link.
http-fetch: func(link-name: string, method: string, path-and-query: string,
                 request: payload) -> result<payload, actor-error>;  // payload = list<u8>
```

The request/response payloads use protobuf `plexspaces.wasm.v1.HttpFetchRequest` and `HttpFetchResponse`. The host resolves `link-name` against the `OutboundHttpClient` registered in `ServiceLocator`; retries, circuit breaking, and auth injection happen transparently. See the [weather actor examples](#weather-actor-examples-service-link--kv-cache) for all four languages.

### Weather actor examples (service link + KV cache)

End-to-end examples demonstrating outbound HTTP via a named service link combined with KV-based caching. Each example has contract tests (no live node required).

| Language | Location | Contract tests |
|----------|----------|----------------|
| Rust | `examples/rust/apps/weather_actor/` | `cargo test --lib` (4 tests) |
| Python | `examples/python/apps/weather_actor/` | `python test_weather_actor.py` (6 tests) |
| TypeScript | `examples/typescript/apps/weather_actor/` | `node --test` (7 tests) |
| Go | `examples/go/apps/weather_actor/` | `go test ./...` (8 tests) |

All examples:
- Call `http-fetch("weather-api", "GET", "/v1/forecast?...")` via the SDK `ServiceHttpClient`
- Cache the result in KV with a 5-minute TTL (`kv_get` / `kv_put`)
- Declare `[[required_service_links]]` with `link_name = "weather-api"` in `app-config.toml` (`http-fetch` refuses links the application did not declare)
- Include `build.sh` and `test.sh` (live node run by default; `--contract-only` skips it)

### Outbound gRPC by link (planned)

`OutboundTransport::GRPC` exists in proto; exposing a pooled gRPC channel per link through `ServiceLocator` is **not** yet the same maturity as HTTP—implementations should follow internal node client patterns (`crates/node/src/grpc_client.rs`).

---

## Unified discovery with ObjectRegistry

Use a **single** mental model:

- **Facets** → configured by name on actors; factories live in **`FacetRegistry`** (built-in at startup, custom via node integration).
- **External HTTP endpoints** → configured as **`RuntimeConfig.service_links`**; optional **`publish_to_registry`** exposes them as **`ObjectTypeService`** rows for discovery.
- **Applications, actors, nodes, workflows, tuple spaces** → registered and discovered through the same **ObjectRegistry** API (`Register`, `Lookup`, `Discover`, …).

### `ObjectTypeService` rows for published links

If `ServiceLinkConfig.publish_to_registry` is `true`, the node registers a service object with:

| Field | Typical value |
|-------|----------------|
| `object_id` | `service-link:{link_name}@{node_id}` |
| `grpc_address` | Link `base_url` |
| `object_category` | `outbound-service-link` |
| `capabilities` | `http` or `grpc` according to transport |
| `metadata.labels` | `plexspaces.link_name`, `plexspaces.transport` |

Static catalog registrations for links use tenant **`plexspaces`** and namespace **`runtime`** so they are distinguishable from application-scoped registry traffic.

### gRPC surface

Clients use **`ObjectRegistry`** as documented in [Infrastructure Services — ObjectRegistry](#objectregistry). Filter by `ObjectType`, category, capabilities, or labels consistent with your deployment’s metadata conventions.

---

## Core Services

### ActorService

**Proto**: `proto/plexspaces/v1/actors/actor_runtime.proto`

The ActorService provides comprehensive actor lifecycle management, messaging, and coordination.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `SpawnActor` | Spawn an actor. A refusal is `RESOURCE_EXHAUSTED` (the tenant's actor cap), `FAILED_PRECONDITION` (behavior class not registered), `PERMISSION_DENIED` (scope violation) or `NOT_FOUND`; only up-front validation is `INVALID_ARGUMENT`, and a facet that fails to attach at run time is `INTERNAL` | `SpawnActorRequest` | `SpawnActorResponse` |
| `SpawnActors` | Spawn several actors | `SpawnActorsRequest` | `SpawnActorsResponse` |
| `GetActor` | Answers `UNIMPLEMENTED` (use `GetActorStates`) | `GetActorRequest` | `GetActorResponse` |
| `DeleteActor` | Delete/stop an actor | `DeleteActorRequest` | `Empty` |
| `SendMessage` | HTTP-style tell to actor (fire-and-forget) | `SendMessageRequest` | `SendMessageResponse` |
| `AskReply` | HTTP-style ask to actor (request-reply) | `AskReplyRequest` | `AskReplyResponse` |
| `LinkActor` | Create Erlang-style link | `LinkActorRequest` | `LinkActorResponse` |
| `UnlinkActor` | Remove link | `UnlinkActorRequest` | `UnlinkActorResponse` |
| `PeerLinkActor` | Internal: the peer node's half of a link another node issued (system-only, node-to-node; a user token, an admin's included, is refused). See [Security: Link, monitor, unlink, demonitor](security.md#link-monitor-unlink-demonitor) | `LinkActorRequest` | `LinkActorResponse` |
| `PeerUnlinkActor` | Internal: the peer node's half of an unlink (same policy as `PeerLinkActor`) | `UnlinkActorRequest` | `UnlinkActorResponse` |
| `MonitorActor` | Monitor actor lifecycle | `MonitorActorRequest` | `MonitorActorResponse` |
| `DemonitorActor` | Remove monitor | `DemonitorActorRequest` | `Empty` |
| `ListActors` | Answers `UNIMPLEMENTED` (the dashboard `GetActors` lists actors) | `ListActorsRequest` | `ListActorsResponse` |
| `NotifyActorDown` | Internal: a peer node reports an actor's death | `ActorDownNotification` | `Empty` |
| `CheckActorExists` | Answers `UNIMPLEMENTED` | `CheckActorExistsRequest` | `CheckActorExistsResponse` |
| `GetActorStates` | Batch actor state lookup (at most 1000 ids) | `GetActorStatesRequest` | `GetActorStatesResponse` |
| `StreamMessages` | Bidirectional message stream; answers `UNIMPLEMENTED` | `stream StreamMessageRequest` | `stream StreamMessageResponse` |
| Shard-group RPCs | `CreateShardGroup`, `DeleteShardGroup`, `GetShardGroup`, `ListShardGroups`, `ScaleShardGroup`, `SendToShard`, `BroadcastShardGroup`, `ReduceShardGroup`, `AllReduceShardGroup`, `BarrierShardGroup`, `ScatterGather`, `BulkUpdateShardGroup`, `MapShardGroup` (`ScaleShardGroup` answers `UNIMPLEMENTED`) | `<Name>Request` | `<Name>Response` (`DeleteShardGroup`: `Empty`) |
| `SendToShard` selection | Exactly one of `partition_key` (same key, same shard) and `load_balancing` (`ROUND_ROBIN`, `LEAST_LOADED` by real mailbox depth, `RANDOM`); both or neither is `INVALID_ARGUMENT`. A member on another node has no readable depth and counts as idle until a load is reported ([design](detailed-design.md#sendtoshard-key-routing-and-load-balancing)) | `SendToShardRequest` | `SendToShardResponse` |

#### FaaS-Style Invocation

The actor runtime exposes separate RPCs for ask and tell semantics:

- **`AskReply`** handles request-reply over `GET /api/v1/actors/{namespace}/{actor_type}`, `GET /api/v1/actors/{namespace}/{actor_type}/ask`, and `POST`/`PUT` on the `/ask` path.
- **`SendMessage`** handles fire-and-forget delivery over `POST`/`PUT /api/v1/actors/{namespace}/{actor_type}`.
- When authentication is enabled, `tenant_id` is derived from the JWT and is not part of the actor HTTP path.
- `GET` is not supported for `SendMessage`.

```
GET  /api/v1/actors/{namespace}/{actor_type}         - AskReply
GET  /api/v1/actors/{namespace}/{actor_type}/ask     - AskReply
POST /api/v1/actors/{namespace}/{actor_type}         - SendMessage
PUT  /api/v1/actors/{namespace}/{actor_type}         - SendMessage
POST /api/v1/actors/{namespace}/{actor_type}/ask     - AskReply
PUT  /api/v1/actors/{namespace}/{actor_type}/ask     - AskReply
```

### NodeService

**Proto**: `proto/plexspaces/v1/node/node.proto`

Node management, cluster operations, and health monitoring.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `GetReleaseSpec` | Get node configuration (secrets masked) | `GetReleaseSpecRequest` | `GetReleaseSpecResponse` |
| `RegisterNodes` | Register multiple nodes (batch) | `RegisterNodesRequest` | `RegisterNodesResponse` |
| `UnregisterNode` | Remove node from cluster | `UnregisterNodeRequest` | `UnregisterNodeResponse` |
| `ListConnectedNodes` | Paginated node list | `ListConnectedNodesRequest` | `ListConnectedNodesResponse` |
| `StreamConnectedNodes` | Stream for large clusters | `StreamConnectedNodesRequest` | `stream NodeRegistration` |
| `GetMetrics` | Node CPU, memory, operational metrics | `GetMetricsRequest` | `NodeMetrics` |
| `CalculateCapacity` | Resource capacity calculation | `CalculateCapacityRequest` | `NodeCapacity` |
| `ListNodeApplications` | Applications on node | `ListNodeApplicationsRequest` | `ListNodeApplicationsResponse` |
| `GetHealth` | Node health status | `GetHealthRequest` | `GetHealthResponse` |
| `SendHeartbeat` | Heartbeat with capacity info | `SendHeartbeatRequest` | `SendHeartbeatResponse` |
| `ConnectNodes` | Connect to remote nodes (Erlang-style net_adm:ping) | `ConnectNodesRequest` | `ConnectNodesResponse` |
| `DisconnectNodes` | Disconnect from nodes | `DisconnectNodesRequest` | `DisconnectNodesResponse` |
| `Ping` | SWIM protocol ping for failure detection (liveness, cluster name, address, resources; `incarnation` and `updates` are not yet tracked: 0 / empty) | `PingRequest` | `PingResponse` |
| `PingReq` | SWIM indirect probe: answers gRPC `Unimplemented` until the SWIM engine is served over RPC (tracked in PROJECT_TRACKER.md). The failure detector treats a round of indirect probes that all answer `Unimplemented` as "no information": the failed direct ping stands alone and counts `plexspaces_swim_indirect_ping_unavailable` | `PingReqRequest` | `PingReqResponse` |

`NodeService` has no anti-entropy or `SyncMembership` RPC and the SWIM configuration has no anti-entropy interval: membership state comes from probes (`Ping`), registration and the database view only. A probe reply never sets identity (see "SWIM peer identity" in [Security](security.md#namespaces-confine-api-callers-and-deployed-code)).

#### Node connectivity and seed nodes

**Where it lives**: Node connectivity is implemented and owned by **NodeServiceImpl**, not by ServiceLocator. The node creates `NodeServiceImpl`, registers itself as the connectivity instance via `register_node_connectivity(self)`, and passes it into **ApplicationServiceImpl** at construction so that application deploy can connect to `ApplicationSpec.seed_nodes`.

**Automatic connection**:

- **Node startup**: When the node starts, it connects to all addresses in `ReleaseSpec.node.cluster_seed_nodes` using `NodeServiceImpl::connect_to_node_addresses`. This runs after the gRPC server is up.
- **Application deploy**: When an application is deployed with `ApplicationSpec.seed_nodes` set, the deploy path uses the injected `NodeConnectivity` (the same NodeServiceImpl) to call `connect_to_node_addresses(seed_nodes)` so the node registry is populated before the app runs.
- **Seed-node registration model**: `connect_to_node_addresses` makes each seed address a SWIM probe target under a placeholder id; nothing is written to the node cache or the ObjectRegistry for it, so an unanswered seed is never listed or found by `list_nodes`/`lookup_node` or shown on the dashboard. The probe answer carries the remote node's real id and registers the node (cache and ObjectRegistry), replacing the target. One target exists per canonical address:port however often the seed is connected. Cluster mismatches are removed during that reconciliation step.
- **Source of truth**: when shared DB mode is enabled, `NodeRegistry` treats `ObjectRegistry` as authoritative and only returns nodes from the same cluster whose `last_heartbeat` or `updated_at` is within the configured active-node window (default: 24 hours). SWIM supplements this with faster liveness updates but does not replace the backing-store view.
- **Context ownership**: node-registry uses system-owned request context for membership reads and writes so user tenant/namespace context cannot leak into cluster membership state.
- **Cluster labels**: node registrations persist cluster and placement labels in object metadata, and node-registry reconstructs `NodeRegistration.capabilities` from those metadata labels when it reads membership back from object-registry.
- **Environment override**: `plexspaces_common::config_manager::initialize` sets `ReleaseSpec.node.cluster_name` from `PLEXSPACES_CLUSTER_NAME` when that variable is set and non-empty (same precedence as other `PLEXSPACES_*` overrides). Use the same value on every node in a multinode deployment so `ListConnectedNodes` and `from_registry` placement see a consistent cluster label.

**Connect timeout**: For `connect_to_node_addresses` (and when the trait method is called with no timeout), the timeout is **1 second per address**, with a **minimum of 5 seconds** and **maximum of 5 minutes**. An explicit timeout on the gRPC `ConnectNodes` request is used as given (rounded up to whole seconds, at most 5 minutes; an absent one means 5 seconds).

**What the timeout bounds**: after the seed addresses are queued under placeholder ids, the node pings all of them at once (`NodeTransportClient::ping`), and each ping, connection setup included, must be answered within the timeout, so the whole call takes at most one timeout. A seed that answers is `connected` (and gets its SWIM reconcile probe). A seed that times out, answers with an error, or cannot be pinged because the node has no transport is reported in the response's `failed` map (`"timed out after 3s"`, `"probe failed: ..."`, `"NodeTransportClient not available"`) and counted in `plexspaces_node_connect_failures_total{reason}`. It stays a SWIM probe target (never a registered node): the node's SWIM probe loop keeps trying it, backing off up to `probe_backoff_max_ms` (60 s by default) between attempts and never reaping the placeholder, so a seed that starts later is found without a restart. Registered nodes given by node id are adopted without a ping.

**Node-wide inputs**: `NodeServiceImpl::new` and `with_release_spec` take the node's start `tokio::time::Instant`, the node's `HostMetricsSampler` and its process sampler (`Arc<Mutex<ProcessResourceSampler>>`); `DashboardServiceImpl::with_health_reporter` takes the same three, so the node service, the dashboard and the HTTP `GET /api/v1/nodes` route (which shares the node's own `NodeServiceImpl`) report one uptime and read one set of samplers. There is no constructor that makes a sampler of its own. Rejected alternative: each constructor taking its own `Instant::now()` and samplers (the services would report different uptimes and each sample would reset the CPU baseline of the others). A host that hides the process id leaves the process sampler at zero usage with one warning at startup; node construction does not fail over a gauge.

**Cluster matching**: NodeServiceImpl is constructed with a **local cluster name** (`local_cluster`): from `ReleaseSpec.node.cluster_name` when using `with_release_spec`, or empty when using `new()`. When connecting to an address by ping, the node is **registered only if** the remote node’s cluster (from the ping response) matches the effective local cluster (from release spec or `local_cluster`). If both are non-empty and different, the connection is rejected and not added to the registry.

**Already-registered check**: Before pinging, the node service checks whether an address or node ID is already registered (by node_id via `NodeRegistry::lookup_node`, or by address match via listing and comparing `node_address`). Already-registered entries are skipped. Address matching is by canonical key: the scheme is ignored and loopback aliases are equal.

#### Health-Aware Connection

The SDK provides `NodeClient` with production-grade health-aware connection:

- **Liveness Checks**: Uses `SystemService.liveness_probe()` before connecting
- **Readiness Checks**: Uses `SystemService.readiness_probe()` after connecting
- **Exponential Backoff**: Retry with jitter (prevents thundering herd)
- **Parallel Health Checks**: Efficient multi-node connection
- **Graceful Degradation**: Handles partial success gracefully

**SDK Usage**:
```rust
use plexspaces_sdk::NodeClient;

// Health-aware connection (checks liveness, waits for readiness)
let mut node_client = NodeClient::connect("http://localhost:8000").await?;

// Connect multiple nodes with health checks
let resp = node_client.connect_nodes(
    vec!["http://localhost:8092".to_string()],
    None,
    30,
).await?;
```

See [SDK Documentation](sdk.md#node-connectivity-health-aware-connection) for details.

#### Security Features

- `GetReleaseSpec` automatically masks sensitive fields (passwords, API keys, tokens)
- All operations require valid `RequestContext` with tenant isolation

### ApplicationDeployService

**Proto**: `proto/plexspaces/v1/application/application.proto`

Deploys an application that carries a WASM module. Tenant-admin only. It is a service of its own because tonic bounds decoded and decompressed size per service: only this service and `WasmRuntimeService` take a module-sized message (129 MiB), so a compressed member request on `ApplicationService` can never inflate to module size ([Architecture](architecture.md), "Large modules over gRPC").

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `DeployApplication` | Deploy and start an application. A failed start is `INVALID_ARGUMENT` (dependency cycle, missing dependency, invalid setting), `FAILED_PRECONDITION` (dependency not running, not restartable), `UNAVAILABLE` (node shutting down), `DEADLINE_EXCEEDED` (start timeout), `RESOURCE_EXHAUSTED` (the tenant's actor cap), `NOT_FOUND` (unknown application), `ALREADY_EXISTS` (name already registered) or `INTERNAL`; `dependencies` (at most 64 valid names) and `start_timeout` are validated before the module is deployed ([status codes](detailed-design.md#deploy-status-codes-and-request-validation)) | `DeployApplicationRequest` | `DeployApplicationResponse` |

### ApplicationService

**Proto**: `proto/plexspaces/v1/application/application.proto`

Application management on a node: undeploy, status and listing (deploying is `ApplicationDeployService`). Standard 5 MiB message limit.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `UndeployApplication` | Remove application. Running applications that depend on it (`ApplicationSpec.dependencies`) are stopped first and stay registered; `UndeployApplicationResponse.stopped_applications` lists everything stopped, dependents first, then the application ([dependencies](detailed-design.md#application-dependencies)) | `UndeployApplicationRequest` | `UndeployApplicationResponse` |
| `GetApplicationStatus` | Get deployment status | `GetApplicationStatusRequest` | `GetApplicationStatusResponse` |
| `ListApplications` | List all applications | `ListApplicationsRequest` | `ListApplicationsResponse` |

**Listing from clients**: Use gRPC `ListApplications` (for example `plexspaces list --node <gRPC host:port> --json`). Proto `google.api.http` on this RPC feeds generated OpenAPI (`make proto-openapi` → `docs/openapi.json`) and gateway-style tooling; the embedded node’s Axum gateway wires deploy/undeploy (and related) HTTP routes, not a separate list handler—list flows go through gRPC or the CLI.

### SystemService: capabilities not offered yet

`CreateBackup`, `GetConfig` and `GetLogs` answer `UNIMPLEMENTED`: a made-up backup id, an empty settings list or an empty log list would read as a real answer. `ListBackups` answers an empty list (true: no backup exists) and `RestoreBackup` is `UNIMPLEMENTED`. `SetConfig` answers `FAILED_PRECONDITION` (the node configuration is read-only after start). `WorkflowService.ListExecutions` refuses `label_filter`, `started_after` and `started_before` with `INVALID_ARGUMENT` because the storage cannot apply them, and `SignalExecution` stores the signal for the workflow to read by polling (it does not wake a waiting actor).

### SystemService: shutdown

**Proto**: `proto/plexspaces/v1/system/system.proto`

| Method | Description | Caller | Response |
|--------|-------------|--------|----------|
| `BeginShutdown` | Publish NOT_SERVING and drain in-flight requests; the node and its applications keep running | system only | `BeginShutdownResponse` (`drain_completed`) |
| `Shutdown` | Start the node's full shutdown sequence in the background and answer at once | system only | `ShutdownResponse` (`accepted`, `message`) |

`Shutdown` returns before the shutdown has finished, as Envoy's `/quitquitquit` and Consul's `leave` do: the sequence closes the listener and the caller's connection, so no response could report its outcome. `accepted = true` means the sequence was started by this call or was already running or done; a repeated call is accepted and starts nothing. Follow progress with `GetShutdownStatus` or the health status (NOT_SERVING). The limits are the release config's `shutdown` section and the single source of limits: `ShutdownRequest` has only `request_id` and `reason` (field 2), so a caller cannot widen or shorten the operator's budget. `ShutdownResponse` carries `accepted` (field 2) and no success flag. Design and rejected alternatives: [Detailed design](detailed-design.md#in-flight-requests-and-the-drain).

### SystemService: information, health, probes and metrics

**Proto**: `proto/plexspaces/v1/system/system.proto`

| Method | HTTP | Description |
|--------|------|-------------|
| `GetSystemInfo` | `GET /api/v1/system/info` | Node and system information |
| `GetHealth` | `GET /api/v1/system/health` | Custom health summary (Kubernetes probes use `grpc.health.v1.Health` or the three probes below) |
| `GetDetailedHealth` | `GET /api/v1/system/health/detailed` | Per-dependency checks, critical and non-critical; a non-critical failure does not fail the node |
| `LivenessProbe` | `GET /health/live` | 200 when the process is alive; no dependency checks |
| `ReadinessProbe` | `GET /health/ready` | 200 when the critical dependencies are healthy |
| `StartupProbe` | `GET /health/startup` | 200 once initialization has finished |
| `GetNodeReadiness` | `GET /api/v1/system/readiness` | Why the node is or is not ready, beyond SERVING/NOT_SERVING |
| `MarkStartupComplete` | `POST /api/v1/system/health/startup-complete` | Marks startup finished; the node calls it itself after initialization, so use it only for manual tests or external orchestration |
| `GetMetrics` | `GET /api/v1/system/metrics` | System performance metrics |
| `GetShutdownStatus` | `GET /api/v1/system/shutdown/status` | Progress, per-phase durations and outcome of the shutdown sequence |

### UserService

**Proto**: `proto/plexspaces/v1/security/user.proto`. Mounted on the node's gRPC server and gated by the namespace gate.

| Method | HTTP | Description |
|--------|------|-------------|
| `GetOrCreateByEmail` | `POST /api/v1/auth/users/get-or-create` | Look up a user by email or create one (OIDC callback flow) |
| `UpdateUser` | `PATCH /api/v1/auth/users/{user_id}` | Update admin status and profile fields (bounded lengths) |
| `SetUserGrants` | `PUT /api/v1/auth/users/{user_id}/grants` | Replace roles, groups and allowed namespaces; tenant admin only, and an admin cannot grant namespaces it does not hold. Reducing the namespaces revokes API tokens no longer covered |
| `ListUsers` | `GET /api/v1/auth/users` | Admins see all tenants; others only their own |
| `ListTenants` | `GET /api/v1/auth/tenants` | Admins see all; others only their own |
| `CreateApiToken` | `POST /api/v1/auth/tokens` | Create a long-lived API token |
| `DeleteApiToken` | `DELETE /api/v1/auth/tokens/{token_id}` | Revoke a token; owner or admin only |
| `ListApiTokens` | `GET /api/v1/auth/tokens` | The caller's tokens |

### TracingControlService

**Proto**: `proto/plexspaces/v1/admin/tracing_control.proto`. Mounted on the node's gRPC server. All actors default to tracing off; operators enable it selectively.

| Method | HTTP | Description |
|--------|------|-------------|
| `EnableTracing` | `POST /api/v1/admin/tracing/enable` | Enable tracing for a target |
| `DisableTracing` | `POST /api/v1/admin/tracing/disable` | Disable tracing for a target |
| `GetTracingStatus` | `GET /api/v1/admin/tracing/status` | Current tracing status of all configured targets |

### LifecycleEventChannel

**Proto**: `proto/plexspaces/v1/actors/actor_runtime.proto`. Defined in the proto; the node does not mount a server for it yet, so it is not reachable over gRPC.

| Method | Description |
|--------|-------------|
| `SubscribeLifecycleEvents` (`LifecycleEventFilter` → stream `ActorLifecycleEvent`) | Stream actor lifecycle events for observability backends; the filter's `buffer_size` and drop policy (`DROP_OLDEST`, `DROP_NEWEST`, `BLOCK`) set the backpressure behavior |
| `PublishLifecycleEvent` (`ActorLifecycleEvent` → `Empty`) | Node-internal publish path; not for user code |

---

## Coordination Services

### TupleSpaceService

**Proto**: `proto/plexspaces/v1/tuplespace/tuplespace.proto`

Linda-style TupleSpace coordination for decoupled communication.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `Write` | Write tuples to space, all or nothing (DynamoDB: not atomic beyond one chunk) | `WriteRequest` | `WriteResponse` |
| `Read` | Read tuple | `ReadRequest` | `ReadResponse` |
| `Take` | Take tuple (removes) | `ReadRequest` | `ReadResponse` |
| `Count` | Count matching tuples | `CountRequest` | `CountResponse` |
| `Exists` | Whether a matching tuple exists | `ExistsRequest` | `ExistsResponse` |
| `Subscribe` | Subscribe to tuple events | `SubscribeRequest` | `SubscribeResponse` |
| `Unsubscribe` | Cancel a subscription | `UnsubscribeRequest` | `Empty` |
| `BeginTransaction` / `CommitTransaction` / `AbortTransaction` | Transactions | `<Name>Request` | `<Name>Response` |
| `Clear` | Remove every tuple of the space | `Empty` | `Empty` |
| `RenewLease` | Extend a tuple's lease | `RenewLeaseRequest` | `RenewLeaseResponse` |
| `GetStats` | Space statistics | `Empty` | `GetStatsResponse` |

**What is implemented.** Write, Read, Take, Count, Exists, Clear and GetStats work. Subscribe, Unsubscribe, the three transaction RPCs and RenewLease answer `UNIMPLEMENTED`. The fields the service does not act on are refused with `INVALID_ARGUMENT` naming the field (`blocking`, `transaction_id`, `spatial_filter`), never ignored: an ignored `blocking` would return at once with an empty set. The proto bounds are enforced: `request_id` at most 40 characters, a write of 1 to 10,000 tuples, `max_results` 1 to 10,000 (0 means 10,000; a read says `has_more` when more matched), a read timeout of 0 to 3600 s. `Read` refuses `take = true` (use `Take`); `Take` removes one tuple. The `tuple_ids` of a write are the client's ids or fresh ULIDs, echoed back: the store keeps no tuple id, so they cannot be used to address a tuple.

#### Coordination Patterns

- **Spatial Decoupling**: Actors don't need to know each other
- **Temporal Decoupling**: Actors don't need to be active simultaneously
- **Pattern Matching**: Flexible tuple retrieval with wildcards

### ProcessGroupService

**Proto**: `proto/plexspaces/v1/process_groups/process_groups.proto`

OTP-style process groups for group communication.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `CreateGroup` | Create process group | `CreateGroupRequest` | `CreateGroupResponse` |
| `DeleteGroup` | Delete group | `DeleteGroupRequest` | `Empty` |
| `JoinGroup` | Add actor to group | `JoinGroupRequest` | `Empty` |
| `LeaveGroup` | Remove actor from group | `LeaveGroupRequest` | `Empty` |
| `GetMembers` | List group members | `GetMembersRequest` | `GetMembersResponse` |
| `GetLocalMembers` | List the members on this node | `GetLocalMembersRequest` | `GetLocalMembersResponse` |
| `PublishToGroup` | Send to all members | `PublishToGroupRequest` | `PublishToGroupResponse` |
| `ListGroups` | List all groups | `ListGroupsRequest` | `ListGroupsResponse` |

`PublishToGroup` hands the message to each member through the actor registry (a local mailbox, or the member's node over gRPC) under the caller's own tenant and namespace, at most 32 members at once. `recipients_count` is the members it reached and `failures_count` the ones it could not (an id that is not a canonical actor id, an actor that is gone, a refused mailbox); one failing member does not stop the others. Members are stored with the actor's canonical id, which carries its node.

**Group names.** A name is 1 to 255 characters, contains no control character (Unicode Cc), no format character (Unicode Cf: bidirectional overrides, zero-width characters, the byte order mark), no variation selector (including the Mongolian U+180B to U+180D), no Hangul filler (U+115F, U+1160, U+3164, U+FFA0), none of the invisible characters U+034F, U+17B4, U+17B5, U+2800 and U+FFFC, and no whitespace other than the plain space (so not U+2028, U+2029 or the no-break space) and has no `:member` segment (the substring `:member:`, or the name ending in `:member`); anything else is `InvalidArgument`. Storage keys are `tenant:{tenant_id}:group:{name}[:member:{actor_id}]`, so a name with a `:member` segment would address the member key of another group. A `:` anywhere else is allowed (`channel:general`). The registry's key builders apply the rule to every operation (join, leave, delete, get members, publish) on every entry point (gRPC, the WASM host, the channel backend, the facets), and the gRPC service checks it first for a clean `InvalidArgument`. The proto `pattern` of `group_name` is only a coarse first filter; the registry (`validate_group_name`) is the authority for the full rule, including the `:member` segment, which cannot be written as a pattern. Rejected alternatives: refusing every `:` (it breaks names such as `channel:general`), the pattern `^[a-z][a-z0-9_-]*$` (it excludes existing names with upper case, dots, spaces and colons), escaping the separator in the storage key (every stored key and every reader would change for names that are not an attack), and a general-category crate for the invisible-character list (a new dependency for one predicate; a hand-kept list pinned by a test is enough).

**Errors.** The gRPC code and text come from the variant of the registry's `ProcessGroupError`, never from the wording of its message: `InvalidGroupName` is `INVALID_ARGUMENT` (naming the violated rule, never the name), `GroupNotFound` and `ActorNotInGroup` are `NOT_FOUND`, `GroupAlreadyExists` is `ALREADY_EXISTS`, `PermissionDenied` is `PERMISSION_DENIED`, `ShuttingDown` is `UNAVAILABLE`, and `StorageError` and `SerializationError` are `INTERNAL` with a fixed text (the detail goes to the log only). The texts are `group not found`, `actor is not a member of the group`, `group already exists`, `permission denied`, `service is shutting down`, `process group storage failed` and `process group serialization failed`. An error that is not a `ProcessGroupError` is `INTERNAL` with the text `process group operation failed`. The mapping has no wildcard arm, so a new variant must be given a code. Rejected alternative: matching message substrings (a storage error whose text contained "not found" became `NOT_FOUND`).

**REST path.** A REST gateway reads the text after the last literal `:` of the last path segment as a custom verb. `POST /api/v1/process-groups/{group_name}:publish` is therefore unambiguous for a name that contains `:` (`.../channel:general:publish` publishes to `channel:general`). `DELETE /api/v1/process-groups/{group_name}` has no verb, so a name containing `:` must be sent percent-encoded there (`channel%3Ageneral`); the member routes (`.../{group_name}/members`) accept a literal `:`.

### ChannelService

**Proto**: `proto/plexspaces/v1/channel/channel.proto`

Queue and topic messaging with multiple backends. **Status**: defined in the proto, but a node does not register it on its gRPC server; actors and WASM guests use the in-process channel service below.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `CreateChannel` | Create channel | `CreateChannelRequest` | `CreateChannelResponse` |
| `DeleteChannel` | Delete channel | `DeleteChannelRequest` | `DeleteChannelResponse` |
| `Send` | Send a message to a queue | `SendRequest` | `SendResponse` |
| `Receive` | Receive from a queue | `ReceiveRequest` | `ReceiveResponse` |
| `Publish` | Publish message | `PublishRequest` | `PublishResponse` |
| `Subscribe` | Subscribe to channel | `SubscribeRequest` | `stream Message` |
| `Ack` | Acknowledge message | `AckRequest` | `AckResponse` |
| `Nack` | Return a message to the channel | `NackRequest` | `NackResponse` |
| `GetStats` | Get channel statistics | `GetStatsRequest` | `GetStatsResponse` |

Actors and WASM host functions use the in-process `ChannelService` trait, whose every method takes the caller's `RequestContext`: channels are scoped by tenant and namespace, so two tenants using the same channel name never share messages (see the [channel README](../crates/channel/README.md#channelservice-scoping-and-lifecycle)).
The in-process service enforces per-scope and node-wide channel quotas and a maximum message
size, treats `receive_from_queue(.., Some(Duration::ZERO))` as a non-blocking poll, consumes
received messages (at-most-once; the WASM `channel-ack` / `channel-nack` calls return
`not-supported`; `channel-subscribe` delivers to the actor's mailbox), and refuses every call after `shutdown`.

#### Supported Backends

- **InMemory**: Local development, single-node
- **Redis**: Distributed, pub/sub
- **Kafka**: High-throughput streaming
- **NATS**: Lightweight messaging
- **SQS**: AWS managed queues
- **UDP Multicast**: Cluster-wide low-latency

---

## Workflow Services

### WorkflowService

**Proto**: `proto/plexspaces/v1/workflow/workflow.proto`

Temporal-style durable workflow orchestration. Implemented in `crates/services/src/workflow_service/`
on top of the [workflow crate](../crates/workflow/README.md).

> **Status: implemented but NOT mounted.** A node does not register `WorkflowService` on its gRPC
> server today, so none of the RPCs below is reachable on a running node (the dashboard's
> `GetWorkflows` reads the same storage directly). Decision: it stays unmounted until it has
> authorization policy rows in the node's policy table, end-to-end tenant scoping tests and an
> owner review; mounting it without policy rows would leave it either denied or unprotected.
> The planned mount is tracked in `PROJECT_TRACKER.md`.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `CreateDefinition` | Create a versioned definition | `CreateDefinitionRequest` | `CreateDefinitionResponse` |
| `GetDefinition` | Get a definition by id and version (an empty version is the highest version, see below) | `GetDefinitionRequest` | `GetDefinitionResponse` |
| `ListDefinitions` | List the caller's definitions | `ListDefinitionsRequest` | `ListDefinitionsResponse` |
| `UpdateDefinition` | Replace a definition | `UpdateDefinitionRequest` | `UpdateDefinitionResponse` |
| `DeleteDefinition` | Delete a version (or all versions) | `DeleteDefinitionRequest` | `Empty` |
| `StartExecution` | Start an execution of a definition (an empty version is the highest version, see below) | `StartExecutionRequest` | `StartExecutionResponse` |
| `GetExecution` | Get an execution | `GetExecutionRequest` | `GetExecutionResponse` |
| `ListExecutions` | List executions (by status, definition) | `ListExecutionsRequest` | `ListExecutionsResponse` |
| `CancelExecution` | Mark an execution cancelled | `CancelExecutionRequest` | `Empty` |
| `SignalExecution` | Send a named signal | `SignalExecutionRequest` | `Empty` |
| `QueryExecution` | Query `status`, `current_step` or `context` | `QueryExecutionRequest` | `QueryExecutionResponse` |
| `GetStepExecutions` | Get the step history | `GetStepExecutionsRequest` | `GetStepExecutionsResponse` |

#### Paging of the list RPCs

`ListDefinitions`, `ListExecutions` and `GetStepExecutions` (and the dashboard's `GetWorkflows`)
page by keyset: the request carries `page_size` and `page_token`, the response `next_page_token`.
`page_size` 0 is the default (100), a value above 1000 is clamped to 1000, a negative value is
`INVALID_ARGUMENT`. The empty `page_token` is the first page; an empty `next_page_token` is the
last page. The `definition_id` filter of `ListExecutions` and `GetWorkflows` runs inside the
storage query, so every page but the last is full and a token never accompanies an empty page
that the filter caused. The `node_id` filter of `GetWorkflows` lists the executions that node
currently owns in a non-final status only. A `definition_id` with a control
character, space, `!`, `"` or `#` is `INVALID_ARGUMENT`. Still, **a page can hold fewer items than `page_size` while
`next_page_token` is set** (a backend may stop a read early, for example DynamoDB at its
per-call read cap): follow the token, never the page length. A token is bound to the caller's
tenant and namespace ONLY, not to the list that issued it: it is validated for each query, and a
token of another scope, a malformed one, or one whose key parts do not fit the query is
`INVALID_ARGUMENT`. There is no total count. Definitions come in (id, version) order, executions
oldest first by (creation time, id) across all statuses, steps in step-execution-id order; the
same on every backend.

**Wire format of the paged lists.** These messages page by token only: they carry no offset
`page` field (`PageRequest`) and no `PageResponse` with `total_size`, and have no `reserved`
entries. `ListDefinitionsRequest` is `request_id 1, label_filter 2, name_prefix 3, page_size 4,
page_token 5`, `ListExecutionsRequest`
`request_id 1, definition_id 2, status 3, label_filter 4, started_after 5, started_before 6,
page_size 7, page_token 8`, `GetStepExecutionsRequest` `request_id 1, execution_id 2, page_size
3, page_token 4`, `GetWorkflowsRequest` `... status 5, page_size 6, page_token 7`; each response
has `next_page_token = 3`. A client uses the code generated from the current proto. No
SDK in this repository hand-writes these messages (only the generated code, produced by
`make proto`); `docs/openapi.json` is generated by `make proto-openapi`, which needs network.

#### Request scope and errors

Every RPC runs in the tenant and namespace of the request (`x-tenant-id`, `x-namespace`, stamped
by the auth layer). A request without a tenant is `INVALID_ARGUMENT`; a request with a tenant
but an empty namespace is `PERMISSION_DENIED` (workflow storage is never read across namespaces).
An execution or definition of another tenant or namespace is `NOT_FOUND`, exactly like a missing one.

#### Versions

`GetDefinition` and `StartExecution` with an empty version use the highest version of the
definition in the caller's tenant and namespace (`NOT_FOUND` if there is none). Versions are
compared by their dot-separated segments: numeric segments by value (`1.10` is above `1.9`),
other segments as text, a numeric segment below a text one, and a version that continues an
equal prefix above it. `DeleteDefinition` with an empty version deletes every version.

#### Storage

The service holds the node's `WorkflowRunner`, whose `Arc<dyn WorkflowStorage>` is the storage
contract of the workflow crate.
Both backends implement it: `SqlWorkflowStorage` (SQLite or PostgreSQL) and
`DynamoDBWorkflowStorage` (feature `ddb-backend`). Node configuration selects the backend with
`runtime.workflow_provider` (`sqlite`, `postgres`, `dynamodb`; unset means the shared `runtime.db`;
see [installation](installation.md#workflow-storage-provider)), resolved by
`create_workflow_storage_from_runtime`, which the dashboard's `open_workflow_storage` calls. The
`labels` of `StartExecutionRequest` are stored with the execution and returned by `GetExecution`
on both backends. The schema is edited in place, so **a database or DynamoDB table must be
created from the current schema** (see the
[workflow crate README](../crates/workflow/README.md#recreating-existing-databases)).

**`StartExecution` returns at once.** The service takes the node's
`WorkflowRunner` by constructor; `StartExecution` creates the execution owned by the node, runs it
detached and returns the execution id while the execution is RUNNING. It does not block until the
workflow ended: read `GetExecution` (or `QueryExecution`) for the outcome. A runner that is shutting
down answers `UNAVAILABLE`, one at its `max_concurrent_runs` limit `RESOURCE_EXHAUSTED`. `CancelExecution`
goes through the runner as well: a run live on the node is aborted and awaited before the
execution is marked CANCELLED; an execution that runs on another node is only marked CANCELLED and
that node's run stops at its next version-checked write or heartbeat. The service is not mounted
on the node yet; mounting it takes `Node::workflow_runner()`.

Executions are recovered by RESUMING them: the executor replays the walk from the first step and
skips the steps whose COMPLETED row is in the step history, so only unfinished steps run. The step
that was in flight runs again as the next attempt (at-least-once: its side effects must be
idempotent). The executor heartbeats an execution a node owns and stops it if the node loses
the claim; a gracefully stopping node calls `release_ownership` so its executions are claimed at
once. See [detailed design](detailed-design.md#workflow-storage-tenancy-and-recovery).

The storage fences the final writes with compare-and-set on both backends: an execution that is
already COMPLETED, FAILED, CANCELLED or TIMED_OUT is not written again, so **`CancelExecution` of a
finished execution answers `FAILED_PRECONDITION`** (a lost race, not a server error), and a step
execution that was already closed is not completed twice. A definition in which two steps would
share an id (step, parallel branch and map item ids share one namespace) is refused with
`INVALID_ARGUMENT` by `CreateDefinition` and when an execution starts. The `DynamoDbBackendConfig`
credential fields (`access_key_id`, `secret_access_key`) are rejected in the workflow provider
(standard AWS credential chain only).

#### JSON values

A step `config`, an execution `input`/`output`, a step execution `input`/`output`, signal `data` and
query `result` are `google.protobuf.Value`, so any JSON value (object, array, string, number,
boolean, null) is accepted, not only objects.

- `StartExecution.input`: unset means `{}`; an explicit JSON `null` stays `null`.
- Numbers are 64-bit floats on the wire, so integers beyond 2^53 lose precision in the client's
  encoding before they reach the service. A whole number up to 2^53 is stored and read back as a
  JSON integer (`3.0` is `3`). NaN and infinity read back as `null`. (The Rust storage API rejects
  JSON integers beyond 2^53 with a serialization error instead of rounding them.)
- `SignalExecution.data`: a string value that is itself valid JSON is stored parsed
  (`"{\"a\":1}"` is signalled as the object `{"a": 1}`); any other string is stored as is.

### JournalService

**Proto**: `proto/plexspaces/v1/journaling/journaling.proto`

Event sourcing and replay for durable execution. The journal has no gRPC service: it is the in-process `JournalStorage` trait (messages in `journaling.proto`).

### TimerService

**Proto**: `proto/plexspaces/v1/journaling/timer.proto`

Durable timers and reminders. **Status**: defined in the proto, but a node does not register it on its gRPC server (timers and reminders are reached through the `timer` and `reminder` facets).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `RegisterTimer` | Register a one-shot timer | `RegisterTimerRequest` | `RegisterTimerResponse` |
| `UnregisterTimer` | Cancel a timer | `UnregisterTimerRequest` | `Empty` |
| `RegisterReminder` | Register a recurring reminder | `RegisterReminderRequest` | `RegisterReminderResponse` |
| `UnregisterReminder` | Cancel a reminder | `UnregisterReminderRequest` | `Empty` |
| `ListTimers` | List actor timers | `ListTimersRequest` | `ListTimersResponse` |
| `ListReminders` | List actor reminders | `ListRemindersRequest` | `ListRemindersResponse` |

---

## Infrastructure Services

### BlobService

**Proto**: `proto/plexspaces/v1/storage/blob.proto`

Binary large object storage with streaming support.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `UploadBlob` | Upload (or replace by name) | `UploadBlobRequest` | `UploadBlobResponse` |
| `DownloadBlob` | Download blob (streamed) | `DownloadBlobRequest` | `stream DownloadBlobResponse` |
| `DeleteBlob` | Delete blob | `DeleteBlobRequest` | `DeleteBlobResponse` |
| `GetBlobMetadata` | Get blob metadata | `GetBlobMetadataRequest` | `GetBlobMetadataResponse` |
| `ListBlobs` | List blobs | `ListBlobsRequest` | `ListBlobsResponse` |
| `GeneratePresignedUrl` | Presigned GET/PUT URL (`s3`/`embedded` backends) | `GeneratePresignedUrlRequest` | `GeneratePresignedUrlResponse` |

Requests carry no tenant or namespace: every RPC is scoped to the verified caller (`x-tenant-id`,
`x-namespace`). A blob name is unique within that scope and re-uploading it replaces the blob. See
the [blob crate README](../crates/blob/README.md).

#### Supported Backends

- **Local**: File system storage
- **S3**: AWS S3 / S3-compatible (embedded object store)
- **GCS**: Google Cloud Storage
- **Azure**: Azure Blob Storage

### KeyValueService

**Proto**: `proto/plexspaces/v1/keyvalue/keyvalue.proto`

Multi-backend key-value storage for actor state, configuration, registries, leases, and metrics.

#### Architecture

One trait, `plexspaces_common::KeyValueStore` (CRUD, TTL, CAS, increment, batch reads/writes), defined in `common` so actors, facets and the WASM host need no backend dependency. The `keyvalue` crate implements it for each backend; `plexspaces_actor` re-exports it. The node builds the store from `RuntimeConfig.keyvalue_provider` (else `db`).

Backends: SQLite (`:memory:` or file), PostgreSQL, Redis, DynamoDB, S3/Blob (all via feature flags).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `Get` | Get value | `GetRequest` | `GetResponse` |
| `Put` | Put value | `PutRequest` | `PutResponse` |
| `Delete` | Delete key | `DeleteRequest` | `DeleteResponse` |
| `Exists` | Check if key exists | `ExistsRequest` | `ExistsResponse` |
| `List` | List keys with prefix | `ListRequest` | `ListResponse` |
| `MultiGet` | Batch get | `MultiGetRequest` | `MultiGetResponse` |
| `MultiPut` | Batch put | `MultiPutRequest` | `MultiPutResponse` |
| `PutWithTtl` | Put with TTL | `PutWithTtlRequest` | `PutWithTtlResponse` |
| `Cas` | Compare-and-swap | `CasRequest` | `CasResponse` |
| `GetTtl` | Remaining TTL | `GetTtlRequest` | `GetTtlResponse` |
| `Increment` | Atomic increment | `IncrementRequest` | `IncrementResponse` |
| `Decrement` | Atomic decrement (an increment by `-delta`) | `DecrementRequest` | `DecrementResponse` |

`KeyValueServiceImpl` (`crates/services/src/keyvalue_service.rs`) is a thin wrapper over the node's local `KeyValueStore`: the tenant comes from authentication, the namespace from `x-namespace` only (request bodies have no namespace field, so a caller can address only its own scope); a request without a tenant is `UNAUTHENTICATED`. The `buf.validate` limits in the proto are enforced at the boundary (`INVALID_ARGUMENT`): keys 1..=1024 bytes, `request_id` up to 40 characters, `MultiGet`/`MultiPut` 1..=1000 entries, `PutWithTtl` ttl 1 second to 30 days. `NotFound` → `NOT_FOUND`, CAS conflict → `ABORTED`, a non-counter increment or a counter overflow → `FAILED_PRECONDITION`; `Decrement` of `i64::MIN` is `INVALID_ARGUMENT`.

Responses claim only what the store knows: `Delete` is idempotent and returns just the acknowledgement (no `deleted` flag), and `GetTtl` returns a `ttl` only for a key that exists and expires (unset otherwise; use `Exists` to tell a missing key from a permanent one).

REST mapping: `Get`/`Put`/`Delete` use `/api/v1/keyvalue/{key=**}` (keys may contain `/`; percent-encode `:` as `%3A`); the other key-taking operations are `:verb` calls on the collection with the key in the query (`GET /api/v1/keyvalue:exists?key=…`, `:ttl`) or in the body (`POST …:putWithTtl`, `:cas`, `:increment`, `:decrement`), so a key can never collide with a verb.

### ObjectRegistry

**Proto**: `proto/plexspaces/v1/registry/object_registry.proto`

Distributed object registry for **unified discovery**: actors, tuple spaces, applications, workflows, nodes, and **published outbound service links** (`ObjectTypeService` when `ServiceLinkConfig.publish_to_registry` is true). See [Unified discovery with ObjectRegistry](#unified-discovery-with-objectregistry) for link metadata labels and conventions.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `Register` | Register object | `RegisterRequest` | `RegisterResponse` |
| `Unregister` | Unregister object | `UnregisterRequest` | `UnregisterResponse` |
| `Lookup` | Lookup object | `LookupRequest` | `LookupResponse` |
| `Discover` | Find objects by type, category, capabilities or labels | `DiscoverRequest` | `DiscoverResponse` |
| `Heartbeat` | Refresh an object's heartbeat | `HeartbeatRequest` | `HeartbeatResponse` |
| `BatchHeartbeat` | Refresh several heartbeats | `BatchHeartbeatRequest` | `BatchHeartbeatResponse` |
| `ListObjectTypes` | List the object types | `ListObjectTypesRequest` | `ListObjectTypesResponse` |

---

## Operational Services

### MetricsService

**Proto**: `proto/plexspaces/v1/metrics/metrics.proto`

Unified Prometheus-oriented metrics: in-process `metrics` macros, export via `ExportPrometheus`, and typed R.E.D. recording RPCs. `plexspaces_services::metrics_service::install_metrics_recorder(&MetricsConfig)` installs the process-wide Prometheus recorder during `ServiceLocator` initialization, right after the runtime config is resolved (`runtime.metrics` sets the histogram quantiles) (see [Metrics and Prometheus export](metrics.md)).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `ExportPrometheus` | Prometheus text exposition | `ExportPrometheusRequest` | `ExportPrometheusResponse` |
| `GetMetrics` | Structured metric values | `GetMetricsRequest` | `GetMetricsResponse` |
| `ListMetricDefinitions` | Registered metric definitions | `ListMetricDefinitionsRequest` | `ListMetricDefinitionsResponse` |
| `RecordMetric` | Manual counter/gauge (histogram and summary answer `UNIMPLEMENTED`) | `RecordMetricRequest` | `plexspaces.common.v1.Empty` |
| `RecordMessageRouting` | R.E.D. for routing (namespace labels) | `RecordMessageRoutingRequest` | `plexspaces.common.v1.Empty` |
| `RecordActorActivation` | R.E.D. for activation | `RecordActorActivationRequest` | `plexspaces.common.v1.Empty` |
| `RecordChannelMetrics` | R.E.D. for channel operations | `RecordChannelMetricsRequest` | `plexspaces.common.v1.Empty` |

### DashboardService

**Proto**: `proto/plexspaces/v1/dashboard/dashboard.proto`

Dashboard and monitoring UI backend. All RPCs support local dispatch (via `ServiceLocator`) or
remote dispatch (via gRPC to the target `node_id`). Tenant isolation is enforced through
the `x-tenant-id` metadata header stamped from the verified JWT by the node's gRPC auth layer (`node::grpc_auth`).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `GetSummary` | Cluster-level summary counts | `GetSummaryRequest` | `GetSummaryResponse` |
| `GetNodes` | List nodes with metrics and pagination | `GetNodesRequest` | `GetNodesResponse` |
| `GetNodeDashboard` | Full node detail including metrics | `GetNodeDashboardRequest` | `GetNodeDashboardResponse` |
| `GetApplications` | List applications with pagination | `GetApplicationsRequest` | `GetApplicationsResponse` |
| `GetActors` | List actors with filtering + pagination | `GetActorsRequest` | `GetActorsResponse` |
| `GetWorkflows` | List workflow executions of the caller's tenant and namespace (no system scope: `PERMISSION_DENIED` without `x-tenant-id` and `x-namespace`, also on a node without authentication). Reads the one workflow storage opened at node startup (`runtime.workflow_provider`, else the shared `runtime.db`) and shared by the dashboard instances (`FAILED_PRECONDITION` if the node has neither); a storage failure answers a generic `INTERNAL` and the details go to the log. Paged by keyset (`page_size`, `page_token`, `next_page_token`; the messages have no offset `page` and no `total_size`, see "Paging of the list RPCs" under the workflow service; a page can be short while `next_page_token` is set only when a backend stops a read early) | `GetWorkflowsRequest` | `GetWorkflowsResponse` |
| `GetDashboardMetrics` | In-process Prometheus metrics | `GetDashboardMetricsRequest` | `GetDashboardMetricsResponse` |
| `GetDependencyHealth` | Dependency health checks | `GetDependencyHealthRequest` | `GetDependencyHealthResponse` |
| `GetObjects` | Object registry entries (actors, services, VMs, etc.) of the caller's tenant in the requested or current namespace (every namespace the grant lists when none is current); metadata is never returned, and `node_id`/`grpc_address` only in the system scope. The page reports `total_size_known = false` (the registry is not counted); `has_next` is exact, also for a listing forwarded to a peer node | `GetObjectsRequest` | `GetObjectsResponse` |
| `GetKeyValues` | Key/value store entries with prefix filter | `GetKeyValuesRequest` | `GetKeyValuesResponse` |
| `GetTupleSpaces` | TupleSpace stats and sample tuples | `GetTupleSpacesRequest` | `GetTupleSpacesResponse` |
| `GetBlobs` | Blob metadata listing of the caller's exact `(tenant, namespace)` (the same scope as the presigned link and the HTTP download); the page reports `total_size_known = false` | `GetBlobsRequest` | `GetBlobsResponse` |
| `GetBlobPresignedUrl` | Generate presigned download URL for a blob | `GetBlobPresignedUrlRequest` | `GetBlobPresignedUrlResponse` |
| `GetServiceLinks` | Outbound service links of the live catalog (the allow-listed view of `ListServiceLinks`); tenant administrators only (`PERMISSION_DENIED` for a member; every caller of a node without authentication is one) | `GetServiceLinksRequest` | `GetServiceLinksResponse` |
| `GetMetricsTable` | Metrics with label filtering | `GetMetricsTableRequest` | `GetMetricsTableResponse` |

#### Peer calls, node table and scan caps

- **Identity forwarded to a peer:** a dashboard read forwarded to a peer is a delegated node-to-node call (an internal call for the system scope) carrying the tenant, namespace and user the caller was verified with; the inbound metadata is never forwarded as is. A delegated call carries the wildcard grant, so the dashboard authorizes the namespace BEFORE forwarding (a point read forwards a context from `point_ctx`), asks for one namespace at a time where the peer takes one (the object listing), and filters the rows of a tenant-wide answer AFTER it (metric samples). Rejected alternative: forwarding the caller's grant to the peer (the peer would have to trust a header sent by another node; the delegated call is deliberately the trusted channel).
- **Deadline:** every RPC the dashboard sends to a peer node, and the setup of its channel, runs under its own deadline of 5 seconds (`PEER_CALL_TIMEOUT`); an expired RPC deadline is `DEADLINE_EXCEEDED` with a fixed text, and a channel that cannot be set up in time is the same "Node not found" as an unreachable node. Without a deadline one peer that accepts the connection and never answers would hold the request, and the tasks behind the page, for as long as the transport lets it. Rejected alternative: one deadline for the whole request (one slow peer would starve the rest of the read). The application status read adds a budget per node: the channel is obtained once per node, and the setup plus all the status calls for that node's rows on the page share one `PEER_CALL_TIMEOUT` (`within_node_budget`). Without it a slow peer answering each of 1,000 rows just inside the per-RPC deadline would hold the page for about 83 minutes. When the budget runs out the node is not asked again in the scan, the answers it gave stay, and its remaining rows keep their registry status, the same as for a node that fails.
- **Peer errors:** the caller sees fixed text naming the operation, never the peer's message (it can carry addresses, storage details or another tenant's names; the log has it). The peer's status code is kept where the caller can act on it (`PermissionDenied`, `NotFound`, `Unavailable`, `DeadlineExceeded`, `ResourceExhausted`); every other code becomes `Internal`, because a peer's refusal to authenticate this node is not the caller's failure to log in. Rejected alternative: always `Internal` (a denied read looked like a server fault). A node the caller cannot target (unknown, not in its node table, or unreachable) is one `NOT_FOUND` "Node not found", so the answer does not reveal whether a hidden node exists.
- **Peer failure breaker:** `PeerHealth` keeps a circuit breaker per peer. A failure that says the peer cannot be used (`Unavailable`, `DeadlineExceeded`, `Unauthenticated` such as a withheld node token, or a channel that cannot be set up) opens it: for `PEER_FAILURE_COOLDOWN` (15 s, longer than a dashboard refresh) every call to that peer fails at once with the same code and without dialing, then one call goes through and its outcome closes or re-opens the breaker. The failure that opens it is a WARN, calls it refuses are silent, a failure while it is open is DEBUG, and the first answer after it is an INFO (`peer node answers again`). Other codes (`NotFound`, `PermissionDenied`, `Internal`, ...) answer one request, so they never open the breaker (it is shared by every caller) and are logged each time; a peer that gives one still counts as answering. A node that leaves the node table is dropped from the tracker at the next node-table read. Rejected: lowering every failure to DEBUG (a real outage would be invisible) and a per-caller breaker (one tenant's refusal would not protect the peer from the others).
- **Node address:** `Node.node_address` is filled only for the system scope (a node without authentication, or a system-admin caller) and is empty for a tenant, like `cluster_name`; node addresses are cluster topology.
- **Page size:** one constant, `plexspaces_common::MAX_PAGE_SIZE` (1000), is the largest page of every list call, the node-table read, a peer `Discover` call and a peer `ListServiceLinks` call of the dashboard.
- **Node table:** every node view reads the table in one page of at most `MAX_PAGE_SIZE` rows; a table with more rows is `RESOURCE_EXHAUSTED` ("the node table is too large to list"), never a silently truncated list. `GetNodes` sorts and pages the registry rows first, then asks peers for metrics only for the rows of the returned page, concurrently and at most 8 at a time (`PEER_CALL_CONCURRENCY`, a bounded stream, so a slow peer does not hold back the next one), from the same read of the table (the rows and the peer lookups share one read per `GetNodes` request). The cost of a page view is bounded by the page size, not by the number of registered nodes. Below the system scope `Node.cluster_name` is hidden in `GetNodes` and `GetNodeDashboard`, like the cluster fields of the node metrics. `local` and an empty `node_id` name the local node on every node-targeted view. A peer's node row and its metrics come from one lookup of the node table (`GetNodeDashboard`). Full nodes are cluster infrastructure with no tenant: they are the same for every tenant and in every authentication mode (`GetNodes` returns only the id, status, timestamps and, for a tenant, the process memory, CPU and uptime), and a node-targeted view dials a node only when it is REGISTERED in that table (`registered_node`), with the one "Node not found" text for any other. This keeps dialling limited to registered addresses; it is not tenant filtering. Thin nodes (ids `thin:<tenant>:<client>`) belong to a tenant: `GetNodes` and the summary count show a caller below the system scope only the thin nodes of its own tenant (`context_owns_node`), and a thin node is never dialled (it serves no gRPC), so `registered_node` and the peer-metrics lookup skip it. Rejected alternative: hiding full nodes per tenant (it needs a design for node rows, and operators would lose the cluster-wide view). The uptime of the local node is the time since the node's recorded start instant, the one the node service reports.
- **Scan caps:** a listing that scans the registry (forwarded, or local with an `id_pattern`) is bounded twice: the rows the scan reads (10 pages of `MAX_PAGE_SIZE`, `MAX_SCANNED_ROWS` = 10,000, at most 10 pages per namespace, `MAX_SCANNED_PAGES`), beyond which the answer is `RESOURCE_EXHAUSTED` with a fixed text asking the caller to narrow the id pattern or the namespace, and the requested window (`offset + limit`, at most `MAX_SCAN_WINDOW` = 9,999, else `INVALID_ARGUMENT`). The cap is reached only by a row that really exists beyond it: a source that ends exactly at 10,000 rows, or that names a next-page token after its tenth page and has nothing more, is read to its end (one look-ahead page, `MAX_SCANNED_PAGES` + 1, tells which), so a caller sees "narrow the listing" only when more rows are there. The window is one below the row cap because the page plus its look-ahead row is read. With an id pattern the scan reads full pages, so a window that needs more matching rows than the first 10,000 rows hold still ends in `RESOURCE_EXHAUSTED` when the source has more rows. Such a listing cannot push the offset into the registry (a peer's answer is concatenated per namespace and a pattern is matched here), so it reads every row up to the end of the page; a window beyond the cap is refused instead of clamped (the UI would show a short last page as the end of the list). The row cap bounds what the scan has to READ (a pattern that matches little reads far more rows than it returns). A source that repeats a page token ends the read with `INTERNAL` (fixed text); a peer is another node's code, so its paging is checked, not trusted. The remote `GetServiceLinks` read follows the same cap and check. `GetApplications` and the application totals of the node dashboard read the registry under the same row cap (a registry with more application rows is `RESOURCE_EXHAUSTED`). Rejected alternative: returning the rows found so far (a short list would look like the whole answer).
- **Application live status:** the owning peer is dialled at the address of its node in the cluster node table, never at the `grpc_address` of the application registration, because a tenant can write its own application registrations while the node table comes from the nodes themselves (see "Application registrations" in [Security](security.md)); a row naming a node outside the table keeps its registry status. The peers of a page are asked concurrently, one task per node (at most `PEER_CALL_CONCURRENCY`), the rows of one node in turn; a node that fails (or whose table cannot be read) is not asked again in the same scan, and the failure is logged once at debug level because the row keeps its registry status. Rejected alternative: keeping the registration's address and checking it against the table.
- **Forwarded listings share the per-node budget:** the forwarded `GetObjects` and `GetServiceLinks` run the channel setup and all their calls to the node under one `within_node_budget` of `PEER_NODE_BUDGET` (10 seconds, room for a channel setup of up to `PEER_CALL_TIMEOUT` plus the calls), unlike the application status reads, whose budget is `PEER_CALL_TIMEOUT`. A forwarded `GetServiceLinks` answer is checked again on this node: a link that names other tenants only is dropped for a tenant caller (`links_for_caller`), while the system scope and a node without authentication read the links as the peer returns them, like the local listing. A forwarded object scan also makes at most `MAX_SCANNED_PAGES` plus one call per listed namespace in total, so pages with no rows but a token cost calls like any other. A local scan token that is not an offset is `INTERNAL` (the scan mints its own tokens). The node table reader accepts only rows of the system tenant, and an unreadable node table is noted once per application scan. Unset page limits are `DEFAULT_PAGE_SIZE` (100) in the dashboard window, capped at `MAX_PAGE_SIZE`.

#### Scoping decisions

(1) The dashboard builds ONE caller context per request (`dashboard_caller`) from the request metadata and the authentication layer's `AuthLayerApplied` marker, as every other service does, and derives everything else from it. Rejected: reading the node's authentication switch from the service locator (a second copy of what the layer did for this request) and building contexts with `new_without_auth` (unrestricted, so a check on them proves nothing). (2) On a node without authentication a point view (key/value, tuple space, blobs, workflows) belongs to the no-auth tenant `NO_AUTH_TENANT_ID`, the tenant every other store of that node uses for a request that names none; the system scope (empty tenant) cannot address a store keyed by an exact tenant. Rejected: failing the point views on an open node, and mapping the empty tenant to `default` in each store. (3) One row shape for the local and the forwarded object listing; below the system scope `node_id` and `grpc_address` are dropped from both. Rejected: stripping only the forwarded rows. (4) The pattern of an object listing is applied before the page is cut (rows are counted after filtering). Rejected: filtering the cut page (a pattern matching only rows beyond the first page would show an empty list). (5) A page cursor stops a source that repeats a token (`INTERNAL`) or has pages after the cap (`RESOURCE_EXHAUSTED`). Rejected: only the row cap (a source answering empty pages with ever-new tokens would never reach it). (6) `GetDependencyHealth` answers for this node only and reads no caller scope; another node is `INVALID_ARGUMENT`. Rejected: forwarding to the named peer (a peer call per page view for a figure no view depends on) and echoing the requested id (a mislabelled answer).
#### Object listing decisions

(1) `GetObjects` lists the caller's CURRENT namespace (the `x-namespace` header) when the request names none, because the registry browser is a per-namespace view of every object type; a caller without a current namespace gets every namespace it may list. `GetApplications` and `GetActors` list every namespace the grant covers instead. Rejected: making the three views list the same way (it would change what the registry browser shows by default for a caller working in one namespace). (2) The namespaces the grant lists go into the registry QUERY (`DiscoverOptions.namespaces`), so offsets, `has_next` and pages count only visible rows; an unrestricted caller passes `None`. Rejected: filtering rows after the read (short pages, offsets counting rows the caller may not see). (3) A forwarded listing asks the peer for one namespace at a time (a delegated call carries the wildcard grant), follows each answer's page token until `offset + limit + 1` matching rows are in hand and concatenates the answers in namespace order, the registry's own order; the page arithmetic is a pure function (`objects_page`) that checks the caller's tenant and namespace grant again, because a peer answers with the whole tenant. Rejected: one tenant-wide query filtered here (short pages), trusting the per-namespace queries alone (one wrong query would show a namespace or tenant the caller may not see) and a namespace-set field on `DiscoverRequest` (a proto change for one reader). (4) `GetServiceLinks` is for tenant administrators, local or forwarded: a link names an outbound endpoint and its policy, which is tenant configuration rather than data a member works with (`ListServiceLinks` applies its own visibility rule on top); a node without authentication gives every caller the admin role. Rejected: showing members the allow-list view (it discloses endpoints to every user of the tenant). (5) The local view reads the live catalog only, through the one visibility rule of `ServiceLinkAccess::list_links`; no service registered means no links. Rejected: falling back to the static `RuntimeConfig.service_links`, a second copy that carries the credential-bearing fields and every tenant's allow-list and bypasses that rule.
- **Local store errors** reach the caller as fixed text (`<operation> failed`) with the detail only in the log, like peer errors.

#### HTTP Routes

The dashboard crate exposes the views as HTTP GET/POST endpoints under `/api/v1/dashboard/*` (`GetWorkflows` has no HTTP route; the HTML pages are served next to them):

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/api/v1/dashboard/summary` | GET | Cluster summary |
| `/api/v1/dashboard/nodes` | GET | Node list |
| `/api/v1/dashboard/node/{node_id}` | GET | Node details |
| `/api/v1/dashboard/applications` | GET | Application list |
| `/api/v1/dashboard/application/{name}` | GET | Application detail |
| `/api/v1/dashboard/tenants` | GET | Tenant list |
| `/api/v1/dashboard/actors` | GET | Actor list |
| `/api/v1/dashboard/actor/{actor_id}` | GET | Actor detail |
| `/api/v1/dashboard/actor/{actor_id}/stop` | POST | Stop an actor |
| `/api/v1/dashboard/dependencies` | GET | Dependency health |
| `/api/v1/dashboard/system-info` | GET | Version, build date, git commit and security status |
| `/api/v1/dashboard/local-recorder-summary` | GET | Chart aggregates of this process's Prometheus recorder (`GetDashboardMetrics` pipeline) |
| `/api/v1/dashboard/objects` | GET | Object registry |
| `/api/v1/dashboard/keyvalue` | GET | KV store entries |
| `/api/v1/dashboard/tuplespace` | GET | TupleSpace stats |
| `/api/v1/dashboard/blobs` | GET | Blob list |
| `/api/v1/dashboard/blob/{blob_id}/presigned-url` | POST | Presigned download URL |
| `/api/v1/dashboard/blob/{blob_id}/download` | GET | Blob download |
| `/api/v1/dashboard/service-links` | GET | Service links |
| `/api/v1/dashboard/metrics-table` | GET | Metrics table |

### SchedulingService

**Proto**: `proto/plexspaces/v1/scheduling/scheduling.proto`

Resource-aware actor scheduling and placement.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `ScheduleActor` | Schedule actor placement | `ScheduleActorRequest` | `ScheduleActorResponse` |
| `GetSchedulingStatus` | Get the status of a scheduling request | `GetSchedulingStatusRequest` | `GetSchedulingStatusResponse` |
| `GetNodeCapacity` | Capacity of one node (system scope; peer nodes only) | `GetNodeCapacityRequest` | `GetNodeCapacityResponse` |
| `ListNodeCapacities` | Capacity of every node (system scope; peer nodes only) | `ListNodeCapacitiesRequest` | `ListNodeCapacitiesResponse` |

### Security configuration messages

**Proto**: `proto/plexspaces/v1/security/security.proto`

There is no `SecurityService`: authentication and authorization are enforced by the tower layer in front of every gRPC and HTTP service (signed ES256 JWTs plus the per-method policy table, see [Security](security.md)). The proto file holds the configuration messages used by the release config (`MtlsConfig`, `JwtConfig`, `OidcConfig`, `ServiceIdentity`). The `AuditLogEntry` and `GetAuditLogs*` messages in the same file are planned, not served: no RPC serves them and nothing writes audit entries (see "Audit Logging" in [Security](security.md)). There are no `Authenticate*` messages, because tokens are signed JWTs validated by the tower layer and no authentication RPC exists or is planned. There are no static API keys: tokens are always signed JWTs.

---

## Runtime Services

### WasmRuntimeService

**Proto**: `proto/plexspaces/v1/wasm/wasm.proto`

WebAssembly module deployment. Actors are not created through this service: deploy an application (`ApplicationDeployService.DeployApplication`, `plexspaces deploy`) and the node instantiates its actors.

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `DeployModule` | Compile and cache a WASM module (tenant admin) | `DeployWasmModuleRequest` | `DeployWasmModuleResponse` |

### FirecrackerVmService

**Proto**: `proto/plexspaces/v1/firecracker/firecracker.proto`

Firecracker microVM lifecycle management. **Status**: the service is defined in the proto and implemented in `crates/services/src/firecracker_service/`, but a node neither builds nor registers it on its gRPC server, so these RPCs are not reachable on a running node. If a later change registers it, the node's policy table already denies every method to every caller (`SystemOnly`, no node access; see [Security](security.md)), because starting host processes and TAP devices needs a platform-operator role that does not exist yet.

What the handlers do when reached:

- `CreateVm` validates the id (`^[A-Za-z0-9_-]{1,64}$`), `vcpu_count` (1-32) and `mem_size_mib` (128-32768) and answers `INVALID_ARGUMENT` otherwise; a duplicate id is `ALREADY_EXISTS`. Kernel, root filesystem and boot arguments are host paths and are never taken from a request: a request that carries `boot_source`, `rootfs`, `drives`, `network_interfaces`, `limits`, `metadata`, `smt` or `track_dirty_pages` is refused with `INVALID_ARGUMENT`, and every VM uses the operator's defaults.
- `BootVm` starts the Firecracker process if the VM was only created, then boots it (`FAILED_PRECONDITION` for a state error, `INTERNAL` with a category-only message for host failures; details are logged).
- `DeployApplication` and `UndeployApplication` answer **`UNIMPLEMENTED`** ("VM application deployment is not implemented"): nothing runs inside a VM yet. `DeployApplication` never creates a VM for an unknown `vm_id`.

There is no in-VM PlexSpaces runtime yet; the intended unit of isolation is one VM per application (see the Firecracker integration design, archived and not published). For lifecycle control from a shell, use the `plexspaces vm` CLI (see [CLI reference](cli.md#firecracker-vm-management)).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `CreateVm` | Create a microVM from a configuration | `CreateVmRequest` | `CreateVmResponse` |
| `BootVm` | Boot an existing VM | `BootVmRequest` | `BootVmResponse` |
| `PauseVm` | Pause VM execution (can be resumed) | `PauseVmRequest` | `PauseVmResponse` |
| `ResumeVm` | Resume a paused VM | `ResumeVmRequest` | `ResumeVmResponse` |
| `StopVm` | Stop the VM and release resources | `StopVmRequest` | `StopVmResponse` |
| `GetVmState` | Get VM state and metadata | `GetVmStateRequest` | `GetVmStateResponse` |
| `ListVms` | List all VMs on the node | `ListVmsRequest` | `ListVmsResponse` |
| `DeployApplication` | Associate an application with a VM (answers `UNIMPLEMENTED`) | `DeployApplicationRequest` | `DeployApplicationResponse` |
| `UndeployApplication` | Remove an application from a VM (answers `UNIMPLEMENTED`) | `UndeployApplicationRequest` | `UndeployApplicationResponse` |

### PoolService

**Proto**: `proto/plexspaces/v1/pool/pool.proto`

Remote use and administration of the node's elastic pools (`PoolServiceImpl`, `crates/services/src/pool_service.rs`), a thin wrapper over `ElasticPoolService`.

- **Scope**: tenant and namespace come from the authenticated context (`x-namespace`); bodies carry neither, so a caller reaches only its own pools.
- **Roles**: `Checkout`, `Checkin`, `GetStats` and `StreamMetrics` need a member; `CreatePool`, `DeletePool`, `Scale`, `Drain`, `PauseScaling` and `ResumeScaling` need a tenant admin, because they spend the scope's worker quota. Rejected: members may change pools (any member could exhaust the quota).
- **Errors**: checkout failures a client retries (timeout, exhausted, circuit open, draining, not found) are `CheckoutResponse.error`; the rest are statuses (`NOT_FOUND`, `DEADLINE_EXCEEDED` for a drain that timed out, `RESOURCE_EXHAUSTED` for quota, `FAILED_PRECONDITION` for a stale checkout id or a delete with workers checked out, `ALREADY_EXISTS` for a duplicate create, `INVALID_ARGUMENT`).
- **Create**: `CreatePool` obeys the template rules (name, sizes, `max_size` within the quota) and the quota; a pool of an existing name is refused. Guests have no create call: they use templates.
- **Details**: `Scale` reports the change that happened (the pool clamps to its bounds); `CheckinRequest.healthy` must be set (false replaces the worker); `Scale` counts are read before and after, so a concurrent resize makes them approximate; `StreamMetrics` sends one sample at once, then one per interval (default 5 s, clamped to 1 s..1 h) and ends with the pool. Concurrent streams are bounded by the connection and HTTP/2 stream limits like every streaming RPC (rejected: a per-scope cap, a second mechanism).

#### RPCs

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `CreatePool` | Create actor pool | `CreatePoolRequest` | `CreatePoolResponse` |
| `DeletePool` | Delete pool | `DeletePoolRequest` | `DeletePoolResponse` |
| `Checkout` | Take an actor from the pool | `CheckoutRequest` | `CheckoutResponse` |
| `Checkin` | Return an actor to the pool | `CheckinRequest` | `CheckinResponse` |
| `GetStats` | Pool statistics | `GetStatsRequest` | `GetStatsResponse` |
| `Scale` | Resize the pool | `ScaleRequest` | `ScaleResponse` |
| `PauseScaling` / `ResumeScaling` | Pause or resume autoscaling | `<Name>Request` | `<Name>Response` |
| `Drain` | Drain the pool | `DrainRequest` | `DrainResponse` |
| `StreamMetrics` | Stream pool metrics | `StreamMetricsRequest` | `stream PoolMetrics` |

### TaskService

**Proto**: `proto/plexspaces/v1/tasks/tasks.proto`

Submit and follow background tasks (`TaskServiceImpl`, `crates/services/src/task_service.rs`), a thin wrapper over `BackgroundTaskService`. Queues come from `runtime.tasks` ([Installation](installation.md#background-tasks), [design](detailed-design.md#background-tasks)); the service answers `UNAVAILABLE` on a node with none.

- **Scope**: tenant and namespace come from the authenticated context; a task of another scope is `NOT_FOUND`, and `ListTasks` returns only the caller's.
- **Roles**: every RPC needs a tenant member; nothing needs an admin because queues are node configuration.
- **Errors**: `NOT_FOUND` (task or queue), `RESOURCE_EXHAUSTED` (queue full, quota), `INVALID_ARGUMENT` (bad spec, past deadline), `FAILED_PRECONDITION` (cancel of a running or finished task), `UNAVAILABLE` (record store), `INTERNAL`.
- **Semantics**: a task runs at least once; repeating a submit with the same `idempotency_key` returns the first task id; `ListTasks` pages by offset in submission order and does not report a total.

| Method | Description | Request | Response |
|--------|-------------|---------|----------|
| `SubmitTask` | Enqueue a task | `SubmitTaskRequest` | `SubmitTaskResponse` |
| `GetTask` | A task's record | `GetTaskRequest` | `GetTaskResponse` |
| `CancelTask` | Cancel a pending task | `CancelTaskRequest` | `CancelTaskResponse` |
| `ListTasks` | The caller's tasks, optionally by status | `ListTasksRequest` | `ListTasksResponse` |

---

## API Access

### Interactive API Documentation

Explore the PlexSpaces API interactively using Swagger UI:

[![API Documentation](https://img.shields.io/badge/API-Swagger%20UI-85EA2D?style=for-the-badge&logo=swagger)](https://petstore.swagger.io/?url=https://raw.githubusercontent.com/bhatti/PlexSpaces/refs/heads/master/docs/openapi.json)

### gRPC Client

```rust
use plexspaces_proto::actor::v1::actor_service_client::ActorServiceClient;

let mut client = ActorServiceClient::connect("http://localhost:8000").await?;

// Add `authorization: Bearer <token>` metadata when the node has authentication enabled.
let request = tonic::Request::new(GetActorRequest {
    actor_id: "counter//Counter::default@node1".to_string(),
    ..Default::default()
});

let response = client.get_actor(request).await?;
```

### REST/HTTP Gateway

gRPC methods that carry a `google.api.http` annotation in the proto are also served over REST on the node's port (gRPC and HTTP share it):

```bash
# Invoke actor (FaaS-style)
curl -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/actors/default/counter
```

---

## See Also

- [Architecture Overview](architecture.md)
- [Getting Started](getting-started.md)
- [Detailed Design](detailed-design.md)
- [Polyglot WASM development](polyglot.md)
- [SDK guide](sdk.md)
- [Use Cases](use-cases.md)
- WIT interface architecture and Component Model roadmap: [wit-design.md](wit-design.md)
