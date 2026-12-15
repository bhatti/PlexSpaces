# Actor - Core Actor Implementation

**Purpose**: Provides the foundational actor abstraction with lifecycle management, behavior composition, and resource-aware scheduling. This is the foundational building block for all distributed computation in PlexSpaces.

## Overview

This crate implements **Pillar 2 (Erlang/OTP Philosophy)** of PlexSpaces. It provides the unified actor model where one powerful actor type has composable capabilities instead of multiple specialized types.

### Architecture Context

This module supports all 5 pillars:
- **Pillar 1 (TupleSpace)**: Actors can coordinate via TupleSpace for decoupled communication
- **Pillar 2 (Erlang/OTP)**: Core implementation of actor model, lifecycle, supervision (`crate::supervisor`)
- **Pillar 3 (Durability)**: Integration with journaling for durable execution (the durability facet)
- **Pillar 4 (WASM)**: Actors can execute as WASM modules (via behavior abstraction)
- **Pillar 5 (Firecracker)**: Actors can run in isolated microVMs (via node placement)

### Component Diagram

```text
plexspaces_proto (ActorState, Message)
       |
       v
plexspaces_actor (this crate)
  actor_instance   runtime container: lifecycle, message loop, facets
  behavior         OTP-style behaviors (GenServer, GenEvent, GenStateMachine, Workflow)
  supervisor       supervision trees and restart policies
  actor_registry, actor_factory_impl, actor_ref, virtual_actor_manager, service_locator
       |
       +---> plexspaces_channel (mailbox: priority, backpressure, durable backends)
       +---> plexspaces_facet (interceptors, lifecycle hooks)
       +---> plexspaces_journaling (durability facet, replay, checkpoints)
       |
       v
plexspaces_node (hosts actors, spawns them through the actor factory)
```

## Key Components

- **ActorInstance**: Runtime container of one actor with static lifecycle, message loop and dynamic facets (`src/actor_instance/`; the behavior trait is `Actor`)
- **ActorRef**: Lightweight, cloneable handle for sending messages to actors
- **ActorBuilder**: Fluent API for creating actors with configuration
- **ActorState**: Lifecycle state enum (Creating, Activating, Active, Inactive, Stopping, Deactivating, Terminated, Failed) - the proto enum
- **ResourceProfile**: Resource-aware scheduling profiles (CpuIntensive, IoIntensive, Balanced, etc.)
- **ResourceContract**: QoS guarantees for actors (max CPU, memory, IO, etc.)
- **ActorHealth**: Health status tracking (Healthy, Degraded, Stuck, Failed)

## Module Layout

Each large concern is a directory whose `mod.rs` only declares modules and re-exports the public
items; tests live in `tests.rs` or `tests/` next to the code. Module docs of each `mod.rs` list
the files.

| Module | Files | Role |
|--------|-------|------|
| `actor_instance/` | `instance`, `startup`, `shutdown`, `lifecycle`, `facets`, `message_loop`, `process_message`, `exit_signal`, `state`, `replay`, `metrics` | Runtime container of one actor |
| `actor_registry/` | `registry` (state, `ScopedActorKey`), `registration` (register, scoped teardown), `lookup`, `resolve`, `messaging` (tell/ask, one routing rule), `dispatch` (local delivery and virtual actor activation), `hierarchy`, `links_monitors`, `termination`, `termination_watch` (the per-actor watcher and the single teardown every spawn path arms), `metrics` (routing handles per scope), `lifecycle_events` (per-tenant subscriptions, at most 256 live per registry), `error` | The node's registry: live actors, indexes, links/monitors, delivery. Every per-actor map, including the link and monitor tables, is keyed by tenant and actor id |
| `virtual_actor_manager/` | `manager`, `registry` (tenant-keyed metadata store), `types`, `registration`, `activation`, `activation_guard` (single-flight activation), `passivation` (LRU eviction and idle passivation), `namespace`, `wasm_payload` | Orleans-style virtual actor metadata and lifecycle bookkeeping, scoped by tenant |
| `actor_ref/` | `reference`, `tell`, `ask`, `message_sender`, `request_id`, `error` | Location-transparent handle |
| `actor_factory_impl/` | `factory`, `spawn` (from a spec), `built_actor`, `virtual_spawn` (a lazy spawn returns a registry-routed `ActorRef`), `activation` (reactivation), `stop`, `scope`, `object_registry`, `typed` | Spawning, activating and stopping actors |
| `builder/` | `build`, `spawn` | `ActorBuilder` |
| `process_groups/` | `membership`, `queries` | Pub/sub groups on the key-value store; every operation authorizes the context's namespace (and a member's) with `authorize_namespace` and works on the caller's own context (`PermissionDenied` otherwise) |
| `supervisor/` | `state`, `strategy`, `builder`, `tree/` (`construction`, `children`, `supervisor_children`, `child_trait`, `dynamic`, `queries`, `relations`, `lifecycle`, `shutdown`, `rebuild` (a failed child supervisor is rebuilt from its declared specs), `tests`), `restart/` (policy, failure, child exit, child and supervisor restart), `tests/` | Supervision trees |
| `behavior/` | `genserver`, `genevent`, `genfsm`, `workflow`, `message_type`, `mock` | OTP-style behaviors |
| `facet_factories/` | `lock`, `registry`, `process_group`, `simple`, `config` | Factories for facets built from config |
| `typed_refs/` | `genserver`, `fsm`, `event`, `workflow`, `errors`, `timeouts` | Typed wrappers over `ActorRef` |
| `health/` | `checker`, `reporter`, `service/` (`reporter`, `checks`, `evaluation`, `in_flight`, `lifecycle`, `service_status`, `tests`) | Health probes and graceful shutdown. `PlexSpacesHealthReporter::in_flight_requests()` is the `InFlightRequests` counter (one atomic plus a guard, `begin()`; no lock per request) that the node's server layer feeds; readiness reads it as the queue depth and `drain_requests(timeout)` waits for it to reach zero. `enter_shutdown()` only flips the node to NOT_SERVING (idempotent, the hook runs once); `begin_shutdown(timeout)` is `enter_shutdown()` then `drain_requests(timeout)`. The guard's drop is one `Release` subtraction and `begin()` one `Relaxed` add (no lock, no allocation); a queue-depth crossing is not published from the guard, watchers see it at the next evaluator run. `PlexSpacesHealthReporter::overall_serving_status()` is the one aliveness+readiness rule for the `grpc.health.v1` whole-node status. Probes read a shared, read-through cache of the readiness checkers' results (single flight in a task the reporter owns, so a cancelled probe does not discard the run; each checker contained if it panics, its 5 s timeout enforced inside the checker wrapper via `check_within_timeout` with an evaluator backstop 1 s later; shutdown wins over a late `mark_startup_complete`). `serving_status_of(name)` / `HealthSnapshot::status_of(name)` map the `grpc.health.v1` names: empty = overall, `liveness`, `readiness`, `startup`, else the service's own status; `run_evaluator()` keeps it fresh every `monitoring_interval` (5 s default, 1-60 s, +-10% jitter) and `subscribe()` returns a `watch` receiver of `HealthSnapshot` statuses that lifecycle events and refreshes update. The liveness/readiness probe counters carry a `source` label (`probe`, `background`) and do not count publishes, `is_ready()` or read-through refreshes. The node's `Watch` follows `subscribe()`; there is no polling accessor |
| `object_registry/` | `registry` (register, lookup, discover, unregister), `health` (heartbeats and health transitions), `alias` (alias cache, unique placement), `service` (trait impls), `config`, `metrics`, `error`, `repository/` (`types`, `store`, `sql/`, `ddb/`) | Unified service discovery and its storage backends |

## Namespace grant in the request context

`request_context_from_grpc_metadata` (and so `request_context_from_grpc_request` / `_call`) reads the trusted `x-allowed-namespaces` header (`ALLOWED_NAMESPACES_HEADER`, stamped by the node's auth layers from the verified claims) into `RequestContext.allowed_namespaces`, once per request: a second value is refused and an absent or empty header means no namespaces (fail closed). With authentication on, the final non-empty namespace (header or the client's `namespace` label) must be covered by the grant, else `RequestContextError::NamespaceNotAllowed`; A present `x-namespace` that is not text is refused (never replaced by the label). `request_context_status(&error, FallbackStatus, prefix)` maps that error to `PermissionDenied` and gives every other failure the calling service's own status (`FallbackStatus::InvalidArgument` or `Unauthenticated`) and message prefix. `RequestContextExt::authorize_namespace` is the per-service decision and `derive_in_namespace` the way to build a context for another namespace without losing the grant. `grpc_request_context` also holds the gRPC-facing helpers every service shares: `authorize`, `authorize_context`, `derive`, `authorize_embedded` (actor routing: a canonical actor id names a namespace; a name with `//`, `::` or `@` that does not parse is `InvalidArgument`), `authorize_if_canonical` (the object registry's rule: only an id that parses as a canonical actor id names a namespace; `worker@host` names none), `listable_namespaces(caller)` (the namespaces a list may show the caller, in the `DiscoverOptions.namespaces` shape: `None` = all, `Some(empty)` = nothing; the auth-off and system scopes first, then `namespaces_grant_lists`), and `authorized_request_context` / `authorized_context_from_metadata(metadata, extensions, labels, fallback, prefix)` (extract the context, map the failure with `request_context_status`, authorize its own namespace; the second reads the request's `AuthLayerApplied` marker itself and refuses a request without it as `Unauthenticated`). The process-group registry applies `validate_group_name` in its key builders (`group_key`, `membership_key`, `membership_prefix` return `InvalidGroupName` for a name with a control or format character, a `:member` segment or a bad length), so every operation obeys it. `AuthLayerApplied { auth_enabled }` is the request extension every auth layer inserts on each request it processes (next to `AuthenticatedNodeCall`; extensions never cross the wire): `request_context_from_grpc_request`, `_call` and `authorized_request_context` take the request `extensions` and read it together with the locator's switch (the stricter wins; a request without it is `MissingTenantId`, reported as `Unauthenticated`, on a node that authenticates), and a service without a locator (the scheduler) reads only the marker. `RequestContextExt::can_see_namespace(ns)` is the row predicate of in-memory list filters (the point rule as a boolean; the dashboard uses it, and `listable_namespaces` for storage queries), and `actor_metrics_from_exposition_for_namespace` takes an optional tenant (a namespace name is only unique within a tenant) and an optional node id (the node-wide shard counters are system-scope only). The tests of those services share the caller table in `namespace_test_callers` (feature `test-support`). The grant is never forwarded by `apply_request_context_to_grpc_metadata`. See [Security](../../docs/security.md#namespace-authorization).

## Sender-side namespace grant

`ActorRegistry::tell`, `ask_with_sender` and the `ActorRef` sends refuse a target namespace the sender's grant does not cover (`namespace_reachable_for_messaging`: `internal` passes, auth-off and system contexts are unrestricted by `authorize_namespace`), before the lookup and before any remote hop, with the typed `ActorRegistryError::NamespaceNotAllowed` / `ActorRefError::NamespaceNotAllowed` (one fixed message, identical for an existing and a missing target; services map it to `PermissionDenied`). `link`, `unlink`, `monitor` and `demonitor` authorize every operand, local or remote, at the origin first. `ActorRegistry::remote_hop_error(target, error)` builds the error of every failed remote hop: every caller, admins included, gets the fixed `Send failed: remote node is unavailable`, never the transport text (a node-existence oracle); the detail is logged at debug level. `ActorRegistryError` maps to a gRPC status through one `From<ActorRegistryError> for tonic::Status` (`ActorNotFound` is `NOT_FOUND`, `TooManyAsksInFlight`, `MailboxFull` and `LimitReached` are `RESOURCE_EXHAUSTED`, `InvalidOperation` is `INVALID_ARGUMENT`, `OperationInProgress` is `ABORTED` and retryable) and to an `ActorRefError` through `into_ref_error`. The variants that carry internal detail (`RegistrationFailed`, `LookupFailed`, `UnregistrationFailed`, `SendFailed`, `DependencyUnavailable`) answer `INTERNAL` with a fixed text and log the detail at debug level. `ActorRegistry::link_from_peer` / `unlink_from_peer` record only this node's half of a link another node issued; the services crate serves them on the internal `PeerLinkActor` / `PeerUnlinkActor` RPCs (a delegated node call only), and the delegated tenant of the call must not be empty. A link records `MAX_LINKS_PER_ACTOR` (1,000) links at most and undoes, on a refusal, only the half its own call created; a remote monitor is announced in the outgoing-monitor table before the call (the watcher must be a registered local actor), so each announced call accepts at most one DOWN that overtakes its reply (a repeated reference is refused). A detached task owns the remote monitor call: when the caller dropped `monitor()` before the reply, the task records nothing and demonitors the peer with the reference it received. Two nodes that link the same pair at once refuse each other with `ABORTED`. A `sender_id` claim outside the grant is refused as well (`claimed_sender_reachable_for_messaging`), so the unrestricted `send_reply` cannot be steered into a foreign namespace. Deployed (guest) code gets its restricted context from `RequestContextExt::deployed_code`; process groups, spawn and `derive_in_namespace` follow from it. See [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code).

## Reliable tell and control messages

`ActorRegistry::tell_reliable_via_service` delivers directly and, on a transient failure (mailbox full, node unreachable; `ActorRegistryError::is_transient`), stores the message in the node outbox for the actor's node (`OutboxService`, at-least-once). A permanent failure (denied namespace, unknown actor) is returned, not queued. `tell` refuses `__`-prefixed control message types (EXIT, DOWN, PING): they ride the unbounded control lane and drive supervision, so only the framework sends them (`tell_framework`). `ask` and the gRPC `SendMessage` route refuse them as well; cross-node EXIT/DOWN go through `ActorService::notify_actor_down` (node-to-node identity only, checked against the recorded link or monitor).

## Behavior registry

`BehaviorRegistry` (`behavior_factory.rs`) maps (tenant, namespace, class) to a constructor. `register(scope, owner, class, constructor)` gives a key to its first `owner` (the same owner replaces it; another owner gets `BehaviorFactoryError::AlreadyRegistered`), `unregister_owner(scope, owner)` removes an application's entries at undeploy, and `create(scope, class, args)` / `is_registered(scope, class)` / `registered_modules(scope)` look up in the spawn's own scope only. The `ServiceLocator` owns the node's ONE registry (`get_behavior_registry()`): applications register into it and none creates its own. See [Actor System](../../docs/actor-system.md#behavior-registration) and [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code).

## Clients manager

`ClientsManager` (`clients_manager.rs`) owns the node's outbound clients: the actor and application service clients for a peer node (pooled channels from `GrpcConnectionManager`, node ids resolved through the object registry and node registry given to its constructor), the actor and node transport clients, and the outbound HTTP client used by service links. Callers reach it through `ServiceLocator::get_clients_manager()`; the locator itself keeps no client. See [Architecture](../../docs/architecture.md).

## Tenant isolation

Every registry operation takes the caller's `RequestContext` and only ever sees that tenant's state:

- `ActorRegistry` keys its live senders, inventory, type index, resource configs, supervision hierarchy and facets by tenant and actor id, so two tenants can run an actor with the same id and stopping one leaves the other untouched. `lookup_actor`, `unregister_with_cleanup` and the other per-actor calls are O(1) and scoped; `tenants_of` is the one unscoped scan, for system-admin operations.
- `VirtualActorManager` keys instances, queued messages, activation guards and LRU tracking by tenant and actor id, and type-level definitions by tenant, namespace and actor type. A tenant can neither message nor activate another tenant's virtual actor; the same type name in two tenants has two independent specs.
- `ActorRef` sends refuse a caller from another tenant for every `ActorVisibility`, `PUBLIC` included. Visibility only narrows access inside the owner's tenant (`PRIVATE`: the actor's namespace). Only internal contexts and the system scope (admin, no tenant) cross tenants; an admin of one tenant does not.

## Object Registry

`object_registry` is the implementation behind the `ObjectRegistry` service-locator trait
(re-exported at the crate root together with `DiscoverOptions` and `RegisterResult`). It
registers and discovers actors, tuplespaces, services, nodes, workflows and applications.
Data models come from `proto/plexspaces/v1/registry/object_registry.proto`.

```text
ObjectRegistryImpl --> ObjectRegistryRepository (trait) --> SQLite | PostgreSQL | DynamoDB
```

| Piece | Path | Notes |
|-------|------|-------|
| Registry | `plexspaces_actor::object_registry::ObjectRegistryImpl` | Every operation is scoped to the caller's tenant and namespace. Only the system scope (`RequestContext::system_admin()`, an admin with no tenant, built by node-internal code and never from headers or claims) reads or cascades across tenants; an admin of one tenant is confined to it. Ids are unique per object type (a node and an actor with the same id are different objects), aliases are unique per tenant and namespace and claimed atomically |
| Storage | `object_registry::repository::{SqliteObjectRegistryRepository, PostgresObjectRegistryRepository}` | Feature `sql-backend` (default). `:memory:` SQLite is the test backend |
| Storage | `object_registry::repository::DynamoDBObjectRegistryRepository` | Feature `ddb-backend`; see the DynamoDB layout below |
| Factories | `object_registry::{create_repository_from_shared_db, create_repository_from_storage_config}` | Pick a backend from `SharedDbConfig` / `StorageProviderConfig` |
| Clock | `plexspaces_common::Clock`, passed to every repository constructor / factory; `ObjectRegistryImpl::new(repo)` reads it through `ObjectRegistryRepository::clock()` | Heartbeats, `created_at`/`updated_at` and the staleness cut-off read it; production passes the node's `SystemClock` (`ServiceLocator::clock()`), tests a `ManualClock`. Registry and repository share it by construction. `in_memory_object_registry_with_clock(clock)` builds a test registry |
| Idempotent failure record | `ObjectRegistry::record_stale_heartbeat_failure(ctx, type, id, StaleObservation)` -> `HeartbeatFailureOutcome::{Recorded, AlreadyRecorded}` | Counts a missed heartbeat at most once per (observed `last_heartbeat`, interval slot) in one atomic write (SQLite/PostgreSQL `UPDATE ... RETURNING`, DynamoDB conditional update on the `failure_slot` attribute). The `failure_slot` column is internal (not in the proto) and cleared by a heartbeat or a `put`; existing databases must be recreated |

Indexed columns (`object_type`, `node_id`, `health_status`, `last_heartbeat`, `object_category`,
`alias`) serve queries; the full registration is kept as a protobuf blob.

**Paging.** `DiscoverOptions` pages either by `offset` (creation order) or by a keyset `cursor`. A `DiscoverCursor` (from `plexspaces_actor`, defined in service-traits) is the registry key `(tenant_id, namespace, object_type, object_id)` after which the next page starts: `DiscoverCursor::First` for the first page, `DiscoverCursor::after(last_entry)` for the next. Cursor pages follow a stable key order of the read that serves them, so entries whose health (or anything else) changes between pages are neither skipped nor repeated, which offset paging cannot promise; the two modes are exclusive (`offset` must be 0). The order is the primary key on the SQL backends and differs per read on DynamoDB (below), and a cursor is only valid for the filter and scope that produced it. SQL backends run `WHERE (tenant_id, namespace, object_type, object_id) > (...) ORDER BY` on the primary-key index (no extra index); DynamoDB rebuilds `ExclusiveStartKey` from the key (table key for scans, plus the `type_index` keys for index queries) and decodes the key of the last entry from its `pk` (length-prefixed, so exact), because `type_index` projects no key attributes. DynamoDB reads in key order only for a caller confined to one tenant and namespace (the `type_index` sort key); a discover that names a node reads the `node_index` (tenant and namespace, then table key order), and any other cross-tenant or cross-namespace scan pages every entry exactly once but in table-scan order, not key order. Label and capability filters live in the blob, so the backends read on until the page is full or the rows end. A cursor is checked against the caller's scope and rejected as `InvalidInput` (gRPC `INVALID_ARGUMENT`) if it names another tenant (any tenant is accepted only in the system scope) or another namespace than the context's. The gRPC `Discover` maps `page_token` / `next_page_token` to `DiscoverCursor::to_token` / `from_token` (an opaque `v1.` hex token built by the shared `plexspaces_common::paging` codec, with only the key shape defined here; it carries no signature, so scope checking, not secrecy, is what keeps a forged token harmless; see [security](../../docs/security.md#page-tokens)) and sets `has_more` exactly; its results are therefore in key order, and `sort_by` / `descending` are rejected with `INVALID_ARGUMENT` rather than ignored. Registration limits tenant, namespace and object id to `MAX_KEY_FIELD_LEN` (255) bytes and rejects NUL in them (it separates the fields of a token), which bounds a token at `MAX_TOKEN_LEN` (1561) characters, the `max_len` of `page_token` / `next_page_token` in the proto. `DiscoverOptions` / `DiscoverFilter` take `health_statuses` (a set; `health_status` is the one-element shorthand and the two are unioned) so one read covers several statuses. `DiscoverOptions` / `DiscoverFilter` also take `node_id` (the owning node; internal only, not on the gRPC `DiscoverRequest`), combinable with the health filter and the cursor; SQL backends use `node_id = ?` served by the node-first `idx_object_registrations_owner_key` index (node, tenant, namespace, object type, id), DynamoDB the `node_index` (see below). The node's actor-liveness sweep uses cursor pages with server-side owner (`node_id` = this node) and HEALTHY-or-DEGRADED filters, so it reads only the actors it owns, each once per sweep. It does not probe other nodes (`GetActorStates` is still used by the monitor GC); the actors of a node that died are marked DEAD by the node-death cascade.

**Health lifecycle.** `record_heartbeat_failure` moves HEALTHY to DEGRADED and, once the failure
count reaches `max_heartbeat_failures` (default 3), to DEAD; a successful `heartbeat` restores
HEALTHY (one write). Only HEALTHY and DEGRADED objects take failures: a failure recorded for a DEAD, STOPPING, STARTING or UNKNOWN object changes nothing and reports its current count and status (so a late failure cannot revive a DEAD object as DEGRADED). The node's stale-heartbeat scan drives only other nodes' node registrations (the node-death cascade); actors are failed by their owner's liveness sweep and other registrations (process-group members, ...) are never heartbeated, so their age is not read as death. Every read path (`get`, `discover` by offset or cursor, `get_by_alias`, DynamoDB scans and index queries) overlays the live health columns and heartbeat time on the stored blob. A DEAD node marks the objects on it DEAD within the caller's scope; the node-death handler of the cluster runs the cascade in the system scope, which reaches every tenant and namespace.

**Unique placement (Orleans grain directory).** `register_with_unique_alias` refuses a second
active holder of an alias (`RegisterResult::AlreadyExists { grpc_address, object_id }`) and
replaces DEAD, STOPPING or UNKNOWN holders. `lookup_by_alias` is served from a per-process
cache (30 s TTL, 10 000 entries, keyed by a tenant/namespace/alias tuple, read under a shared lock and evicted in O(1)) that every alias-changing
write evicts. The cache only remembers who holds an alias (or that nobody does): a cached holder is read again by its key, so the registration returned always carries its current health and no health change (heartbeat, failure, update, node cascade) needs to evict anything. The repository enforces the uniqueness itself: a `put` of another object holding the alias fails with `AlreadyExists`, and the registry reports the winner of a race.

**DynamoDB layout.** One table. Registration items: `pk` = `{tenant byte length}.{tenant}/{namespace byte length}.{namespace}/{object_type}/{object_id}` (the length prefixes make the key injective for any characters; the object type keeps a node and an actor with the same id apart), `sk` = `REG`, plus `tenant_id`, `namespace`, `alias`, `max_heartbeat_failures` and `heartbeat_failure_count`. Alias claims: `pk` = `ALIAS#{scope}/{alias}`, `sk` = `ALIAS`, `owner_pk` = the holder, written in one transaction with the registration under the condition "absent, or already ours", so two nodes racing for an alias cannot both win and `get_by_alias` is a strongly consistent point read. Two GSIs with minimal projections (every projected attribute that changes rewrites the index entry, so a heartbeat writes the base item only): `type_index` (`tenant_namespace`, `object_type_id`; projects the blob, category, node, health, failure count and failure budget, so an index read reports the same health as `get`; a heartbeat rewrites the unchanged healthy values, which DynamoDB does not propagate to an index) for discovery by type in one scope, and `node_index` (`node_id`, `tenant_namespace`; projects health, namespace, object type and category) for node-death cascades and for every discover that names a node: the system scope reaches every tenant with the node alone, a tenant scope is confined by the range key (equality with a namespace, a `begins_with` of the tenant's length-prefixed scope key without one). The type, category, health and namespace filters run on the index entries, the registrations are then read with `BatchGetItem` by table key (consistent reads, 100 keys per request, unprocessed keys retried with backoff and an error if they never clear), and the heartbeat range and label/capability filters are applied to those items, so a system-scope "objects of node N" is a query instead of a filtered scan whose `Limit` applies before the filter. Stale detection (`find_stale_heartbeats`) and a heartbeat-range discover that names no node are still filtered scans; the node runs the stale scan on its own task, not in its heartbeat tick (see the node README). Every update carries `attribute_exists(pk)`, so a heartbeat, failure or health update of a missing object is `NotFound` instead of leaving a key-only item that would break later scans. The table and its GSIs are created on start-up (waiting at most five minutes for it to become active; losing the creation race to another node is fine); there are no migrations, so a table created by an older layout fails the start-up check with the missing index names or under-projected indexes and must be dropped and recreated. A `put` transaction cancelled by a concurrent transaction on the same item (`TransactionConflict`) is retried a few times and then meets the winner's alias claim, so a lost alias race is `AlreadyExists`. The node-death cascade reads `node_index` page by page and updates each page's items 16 at a time. The `ddb-backend` feature is enabled for this crate's own tests through its dev-dependency, so `cargo test -p plexspaces-actor --lib` compiles and unit-tests `ddb/` (item layout, planning, key decoding, schema checks) without a DynamoDB connection. Scans and queries follow `LastEvaluatedKey` pages until enough matches were collected (DynamoDB applies `Limit` before the filter); `count` sums `Select::COUNT` pages and the distinct-tenant listing reads every page, so neither has a ceiling.

**Schema changes edit the original schema in place.** The indexes live in `db/migrations` 002 and in the repository schema (SQL `idx_object_registrations_owner_key`; DynamoDB `node_index` projects object type and category). There are no numbered follow-up migrations, so a database or DynamoDB table created by an older layout must be recreated. The DynamoDB start-up check refuses a table whose indexes project too little.

**Metrics.** `plexspaces_object_registry_operations_total{tenant_id,namespace,operation,outcome}`
(see [Metrics](../../docs/metrics.md#object-registry)).

## Metrics

Actor-owned series use the `plexspaces_actor_*` prefix and are labelled by `tenant_id`, `namespace` and closed enums (`outcome`, `reason`, `operation`, `action`, `phase`, `kind`) plus the bounded `message_type`; actor ids, actor types, parent/child/supervisor ids and error text are never labels. Histograms exist only for routing and handler latency, which the dashboard reads. The routing and registry counters resolve their handles once per `(tenant, namespace)` scope. The catalog (name, type, labels, meaning) is in [Metrics](../../docs/metrics.md); each group has a test that asserts the exact label key set of its series (`cargo test -p plexspaces-actor --lib -- series_carry`).

## Termination watcher and supervision

Every spawn path (factory, `ActorBuilder::spawn`, supervisor add and restart) arms `ActorRegistry::watch_actor_termination` for the started actor. The watcher owns the actor's task and is the **one teardown path**: whatever ended the task (an explicit stop, an EXIT, a panic, an abort, the loop returning), it unregisters the instance it watched (compare-and-remove on the registered sender, so a replacement registered under the same id is never removed), unregisters the actor from the object registry, delivers `__DOWN__` to its monitors, propagates `__EXIT__` to its links (abnormal exits only) and publishes the `Terminated` or `Failed` lifecycle event last, so a subscriber that sees it finds the actor already gone.

A caller that stops an actor (the factory, a supervisor removing, shutting down or restarting a child) does not repeat that cleanup: it announces the reason with `request_stop`, stops the task, and `complete_stop` waits for the watcher to finish. The first announced reason is what monitors receive. An actor without a watcher is torn down by `complete_stop` itself with the same function, so the cleanup exists once. The watcher table is bounded by the live actors.

A supervised child's watcher also reports the exit to its supervisor through a oneshot channel, after the teardown. The supervisor spawns one task per child instance that waits for the report and applies the restart policy (`handle_failure`): Permanent children restart on any exit, Transient children only on an abnormal one, Temporary children never. A stop the supervisor requested is not a failure, and the report of an instance that has already been replaced is ignored. When the restart budget is spent the supervisor emits `MaxRestartsExceeded`, escalates to its parent and drops the dead child. A replacement that cannot be started or registered (start/init error, tenant actor cap) emits `ChildRestartFailed` with a fixed reason, counts as another failure against the restart budget and is retried after the child's backoff (at least 100 ms), outside the restart turn; when the budget is spent the supervisor emits `MaxRestartsExceeded`, escalates and drops the child. A supervisor stops its children one at a time, newest first across workers and child supervisors, so a child outlives the ones started after it, and refuses new or duplicate children once shutdown begins. `Supervisor::failure()` is a watch latched the moment any child of the tree is gone for good (set by the supervisor that loses it and every ancestor), so health does not depend on the bounded event channel.

## Lifecycle events

`ActorRegistry::subscribe_lifecycle_events(&ctx)` returns a `LifecycleSubscription { id, events }`: a bounded queue (`LIFECYCLE_SUBSCRIBER_CAPACITY` = 1024) of the `ActorLifecycleEvent`s of the caller's tenant (every event carries its `tenant_id`; only the system scope receives every tenant's). Publishing never blocks: a subscriber that falls behind misses events (`plexspaces_actor_lifecycle_events_dropped_total`) and one whose receiver is dropped is removed on the next publish. `unsubscribe_lifecycle_events(id)` ends exactly that subscription (its receiver yields `None`).

## Virtual actor activation

Sending to a passivated virtual actor goes through one path: the first caller wins the single-flight `ActivationGuard`, queues its message (at most `MAX_PENDING_MESSAGES_PER_INSTANCE` per instance, a full queue is an error) and activates; the others wait for the guard and then deliver to the live actor. The queued message is held by a handle that withdraws it when dropped, so a failed activation (the caller got an error) or a cancelled caller leaves nothing queued and releases the guard; the next send activates again. Delivering to a live virtual actor refreshes its access stamp (one map lookup and an atomic store); eviction snapshots the stamps and never holds a lock across an await.

Idle passivation uses the same stamps. `VirtualActorManager::new(registry, clock)` takes the `Clock` that stamps activations and accesses; `run_passivation_pass(actor_factory)` stops every tracked instance idle for at least its idle timeout (the `idle_timeout` of its facet, default 5 minutes), each through the factory in its own tenant scope, and returns the ids it stopped. Eager, prewarm and lazy actors are all stamped at activation, an instance whose activation is in flight is skipped, idleness is re-checked once the activation guard is held, and a clock that moves backwards counts as no idle time. The scan is pre-filtered by the stamp alone: an instance younger than the shortest idle timeout of any registration cannot be idle, so only the others pay for a key clone and the facet read of the exact check. The pass stops at most `PASSIVATION_CONCURRENCY` (16) instances at the same time, so one stop that takes the full graceful-stop time delays neither the others nor, because dropping the pass abandons the stops still running, the node's shutdown. The activation guard covers only the idleness check and is released before the stop, because the stop takes the guard itself (`ActorFactoryImpl::stop_actor`), which is what keeps a new incarnation from being activated while the old one is torn down. The accepted window: a message delivered between the check and the stop is harmless, since the stop drains the mail already queued and later mail activates the actor again; the actor is passivated although it was just used, never the message lost. `Node::start` starts a loop that calls the pass every 10 s (`Node::start_idle_timeout_monitor`; `Node::shutdown` stops it before the applications stop); tests pass a `ManualClock` and either call the pass directly or run the loop under paused Tokio time, so nothing waits. The loop is the only place that refreshes the stamp (registry dispatch and activation do not), so a passivated or already-stopped virtual actor stays out of the way: stopping one that is not running announces no deactivation. Every delivery path ends in the actor's message loop, which holds an `AccessHandle` (injected when the loop is built, `None` for non-virtual actors) and touches the stamp before and after each message: one clock read and one atomic store. A busy actor therefore stays active however it is messaged (direct `ActorRef`, registry, remote).

## Draining on a graceful stop

Passivation, LRU eviction and an explicit stop all end in `ActorStateHandle::stop_actor` and so in
one sequence (`actor_instance/shutdown.rs`), modelled on Go's `http.Server.Shutdown` and a
Kubernetes termination grace period. The stop first **closes the mailbox to new data messages**
(`Mailbox::close_intake`), then signals the message loop with a drain deadline
(`MESSAGE_DRAIN_TIMEOUT`, 5 s, equal to `HANDLER_SHUTDOWN_GRACE` so a backlog is never waited for
longer than one stuck handler). The loop finishes the message it is handling, keeps dequeuing until the
mailbox is empty or the deadline has passed, and only then terminates the actor. Before this, the
loop's shutdown arm won over queued messages, so an ask queued behind an eviction was dropped and
failed at its own timeout.

- **Messages queued before the stop are handled**, in order, and answered.
- **Messages sent during the drain are refused by the draining actor and handed to its successor.**
  The mailbox returns the message inside `MailboxError::Closed` (proto code
  `MAILBOX_ERROR_CLOSED`); `ActorRef` surfaces it as `ActorRefError::ActorStopping(message)` (metric
  reason `actor_stopping`). The registry's dispatch (`actor_registry/dispatch.rs`) takes the message
  back. For a **virtual actor** it does not wait for the old incarnation: the sender may be the
  draining actor's own handler (a self-tell, a timer, a cycle through it), and waiting would
  deadlock it against its own teardown. The message instead joins the instance's activation queue
  (the **successor queue**, bounded by `MAX_PENDING_MESSAGES_PER_INSTANCE`, FIFO, so one sender's
  order is kept; `VirtualActorManager::defer_to_successor`) and the call returns at once, counted in
  `plexspaces_actor_deferred_to_successor_total{tenant_id,namespace}`. One task per instance waits
  for the old incarnation's teardown (`await_teardown`), then sends the queued mail again, which
  activates the next incarnation through the usual single-flight activation. A full queue fails the
  send (`plexspaces_actor_messages_failed_total{reason="successor_queue_full"}`); mail that cannot
  be delivered to the successor is dropped and counted (`successor_delivery_failed`), and a queue
  whose delivery makes no progress for eight rounds (the actor keeps refusing mail) is abandoned
  with each message counted (`successor_abandoned`). For any other actor the sender gets a
  `SendFailed("... is stopping ...")` error.
- **After the deadline the actor terminates anyway.** What is still queued in an in-memory mailbox is
  dropped, logged at `warn` and counted in `plexspaces_actor_drain_dropped_total{tenant_id,namespace}`;
  a handler still running at the deadline gets `HANDLER_SHUTDOWN_GRACE` more and is then cancelled
  and nacked. A durable mailbox keeps its backlog (and the nacked message) for the next incarnation
  and counts nothing; an in-memory mailbox cannot redeliver, so the cancelled message is counted in
  `plexspaces_actor_drain_dropped_total` too. In-memory mail is therefore not guaranteed across a
  stop: what is left at the deadline is dropped and counted, never silently lost.
- **The teardown is cancel-safe.** The whole sequence (close intake, drain, grace, durable flush,
  `terminate` hooks, facet detach, the `Terminated` state) runs in a task of its own
  (`ActorRuntimeHandle::terminate`). A caller that times out or is dropped stops waiting but does
  not cut the teardown short, so an actor is never left `Stopping`. A second stop of an actor that is
  being torn down **joins** the running teardown (`ShutdownOutcome::Joined`) instead of starting
  another, so `terminate()` runs at most once; `Skipped` is an actor that was not running and
  `Completed` the call that ran the sequence.
- **Unchanged:** crashes, the EXIT-signal and poisoned-instance paths (they end the actor from inside
  its loop and never close the mailbox or drain), supervisor `BrutalKill` (the child task is aborted)
  and an actor whose stop handle is dropped.

`MAX_GRACEFUL_STOP` (what the termination watcher and supervisors wait for) is the drain plus the
handler grace plus the durable flush, 40 s. Tests cover the drain with a gated handler, the deadline
under paused time, the refusal with the message handed back, and the end-to-end eviction race on a real
node (`virtual_actor_comprehensive_tests::test_eviction_drains_its_victim_and_reactivates_it_for_mail_that_arrives_meanwhile`).

## Design Principles

### Static vs Dynamic Design

This module follows PlexSpaces' "Static for core, dynamic for extensions" principle:

**Static (Core, Always Present)**:
- `ActorInstance.id`: Every actor needs unique identity
- `ActorInstance.state`: Every actor has lifecycle state
- `ActorInstance.behavior`: Every actor processes messages
- `ActorInstance.mailbox`: Every actor receives messages
- Lifecycle: activation and deactivation transitions run for every actor (`start`/`stop`)

**Durability (Pillar 3)** is a facet, attached when the actor declares it (`facets = ["durability"]`).

**Dynamic (Extensions via Facets)**:
- WASM Migration: State-only migration via WASM runtime (see `wasm.proto`)
- Metrics: `MetricsFacet` for Prometheus integration
- Tracing: `ExecutionTraceFacet` (in `plexspaces-journaling`) for execution traces

### Resource Awareness (Quickwit-Inspired)

Actors declare resource profiles and contracts upfront:
- **ResourceProfile**: Type of resources consumed (CPU, Memory, IO, Network, Balanced)
- **ResourceContract**: QoS guarantees (max CPU%, memory bytes, IO ops/sec)
- System uses these for intelligent placement and scheduling

### Proto-First Design

All actor state and messages use Protocol Buffer definitions:
- `proto/plexspaces/v1/actors/actor_runtime.proto` defines Actor, Message, ActorState
- This module implements the logic using generated proto types
- Ensures wire compatibility for distributed actor communication

## Actor Lifecycle

```text
Creating -> Activating -> Active -> Stopping -> Deactivating -> Terminated
                 |
                 +--> Failed   (Actor::init returned an error)
```

### Lifecycle States

- **Creating**: Actor is constructed and not started
- **Activating**: `start()` is running init and the facet and behavior setup hooks
- **Active**: Actor is running and processing messages
- **Inactive**: Actor is suspended and may be stopped
- **Stopping / Deactivating**: the teardown is running termination hooks and detaching facets; a second stop in this window does nothing
- **Terminated**: Actor has stopped; written once, after the last teardown hook returned
- **Failed**: `init()` failed; the cause is available from `ActorInstance::error_message()`

`start()` runs, in order: `Actor::init`, the facets' `on_init_complete`, the behavior's `on_facets_ready`, then spawns the message loop. Every way of ending an actor runs the same teardown: an explicit `stop()` (or the registry's stop), an EXIT from a linked actor that the actor does not survive, a failing `handle_exit`, the drop of every handle that could stop the actor, and a poisoned runtime instance (a `BehaviorError::InstancePoisoned` from the behavior, which the WASM behavior returns when wasmtime reports `cannot enter component instance`). The teardown stops the loop, flushes a durable mailbox, runs the facets' `on_terminate_start`, the behavior's `on_facets_detaching` and `terminate`, detaches all facets (clearing the durability recorder), balances the active gauge and ends in `Terminated`. `plexspaces_actor_terminate_total` carries the cause in its `reason` label (`shutdown`, `linked_exit`, `exit_handler_failed`, `poisoned`, `owner_dropped`).

A stop gives the handler in flight a 5 second grace period (the same for in-memory and durable mailboxes). A handler that outlives it is cancelled, its message is nacked and the loop leaves; the task is aborted only if the loop does not react. A loop task that panics runs no teardown and leaves the state `Active` until `stop()` is called. The source layout is described in the module docs of `src/actor_instance/mod.rs`.

## Usage Examples

### Basic Actor Creation

Actors are defined with the SDK annotations and spawned through the node's service locator, which builds the mailbox, attaches the declared facets and registers the actor:

```rust,ignore
use plexspaces_sdk::{gen_server_actor, handler, json, plexspaces_handlers, spawn, RequestContext, RequestContextExt};

#[gen_server_actor]
struct Counter { count: i32 }

#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message)
        -> Result<serde_json::Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
let counter = spawn(&ctx, service_locator, "counter-1", "namespace", Counter { count: 0 }).await?;
```

The actor name is the client-facing identity input. It should be unique within the namespace and node scope; the runtime combines it with the behavior type, namespace, and node ID to construct the canonical `ActorId`.

### Actor Reference (ActorRef)

```rust
use plexspaces_actor::{ActorId, ActorRef};
use plexspaces_proto::actor::v1::ActorVisibility;

// `registry` is the node's `Arc<ActorRegistry>` (an `ActorRef` holds only the registry, not the
// whole service locator).
let actor_id = ActorId::new("counter", "gen_server", "default", "node1")?;
let actor_ref = ActorRef::local(
    actor_id.clone(),
    "tenant",
    "default",
    mailbox,
    registry.clone(),
    ActorVisibility::ActorVisibilityPublic,
);

let remote_actor_id = ActorId::new("counter", "gen_server", "default", "node2")?;
let remote_ref = ActorRef::remote(
    remote_actor_id,
    "tenant",
    "default",
    "node2",
    registry,
    ActorVisibility::ActorVisibilityPublic,
);

// Send message (fire-and-forget) - same API for local and remote
use plexspaces_actor::RequestContext;
let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
actor_ref.tell(&ctx, message.clone()).await?;
remote_ref.tell(&ctx, message).await?;

// Ask pattern (request-reply)
let reply = remote_ref
    .ask(&ctx, new_message("get"), Duration::from_secs(5))
    .await?;
```

**Design**: `ActorRef` is location-transparent. Both variants route through the node's `ActorRegistry`, which forwards remote sends over the pooled gRPC client of the target node (one client per node, shared across all ActorRefs to that node). This scales to hundreds of thousands of ActorRefs without creating excessive connections.

### Dependency injection

Components receive the one service they use. The `ServiceLocator` is held by `ActorContext` (the SDK's service accessor) and `ActorFactoryImpl`, and taken as a parameter by `ActorBuilder::build`/`spawn` and the gRPC request-context helper `request_context_from_grpc_request` (which only reads whether auth is enabled; `request_context_from_grpc_metadata` is the pure function behind it):

| Component | Receives |
|-----------|----------|
| `ActorRef` | `Arc<ActorRegistry>` (held weakly: the registry owns its senders) |
| `Supervisor`, `SupervisorBuilder` | `Arc<ActorRegistry>`, `Arc<FacetRegistry>` |
| `register_virtual_actor_definition`, `register_virtual_actor_type_consistent` | `&VirtualActorManager` |
| `LockFacetFactory` / `RegistryFacetFactory` / `ProcessGroupFacetFactory` | `LockManager` / `ObjectRegistry` + `auth_enabled` / `ProcessGroupService` |
| `GrpcActorTransportClient` / `GrpcNodeTransportClient` | `ObjectRegistry` + `NodeRegistryTrait` + `GrpcConnectionManager` / `GrpcConnectionManager` |
| `start_monitor_gc_task` | `NodeRegistryTrait` |
| `PlexSpacesHealthReporter` | a shutdown hook (`ShutdownHook`) |
| `ActorInstance::new` | the actor's final `ActorContext` |

`TestServiceLocatorStub` (a locator that provisions nothing) exists only for tests, behind the `test-support` feature.

### Resource-Aware Actor

```rust,ignore
use plexspaces_actor::resource::{ResourceContract, ResourceProfile};

let actor = ActorInstance::new(id, behavior, mailbox_pair, context)
    .with_resource_profile(ResourceProfile::ResourceProfileCpuIntensive)
    .with_resource_contract(ResourceContract {
        max_memory_bytes: 100 * 1024 * 1024,
        max_cpu_percent: 80.0,
        max_io_ops_per_sec: Some(1000),
        guaranteed_bandwidth_mbps: None,
        max_execution_time: None,
    });
actor.validate_resources().await?;
```

## Performance Characteristics

- **Actor creation**: < 1ms (in-memory)
- **Message delivery**: < 10μs (local), < 1ms (remote)
- **State transition**: < 100μs (Activating -> Active)
- **Memory per actor**: < 1KB (idle), < 10KB (active with state)

## Testing

```bash
# Run all actor tests
cargo test -p plexspaces-actor

# Check coverage
cargo tarpaulin -p plexspaces-actor --out Html
open tarpaulin-report.html

# Run doc tests
cargo test --doc -p plexspaces-actor
```

## Dependencies

This crate depends on:
- `plexspaces_proto`: Actor message definitions, state enums
- `plexspaces_channel::mailbox`: Message queue abstraction with priority and backpressure
- `plexspaces_journaling`: Durable execution and replay for fault tolerance
- `plexspaces_facet`: Dynamic capability composition (mobility, metrics, etc.)
- `plexspaces_service_traits`: Common types (ActorId, ActorStateHandle)

## Dependents

This crate is used by:
- `plexspaces_node`: Hosts actors on compute nodes with resource isolation
- `plexspaces_application`: Spawns and stops WASM application actors
- `plexspaces_workflow`: Orchestrates multi-actor workflows

## Features

### TTL Support
Messages support Time-To-Live (TTL) for automatic expiration:

```rust
use plexspaces_actor::new_message;
use std::time::Duration;

let message = new_message("data")
    .with_ttl(Duration::from_secs(30));

// Check if expired
if message.is_expired() {
    // Message has expired
}
```

### Unified ActorRef API
Location-transparent messaging without ActorContext:

```rust
use plexspaces_actor::RequestContext;

let ctx = RequestContext::new_without_auth("tenant-id".into(), "namespace".into());
// Local or remote - same API; pass caller RequestContext for visibility and routing metadata
actor_ref.tell(&ctx, message).await?;
let reply = actor_ref
    .ask(&ctx, request, Duration::from_secs(5))
    .await?;
```

## Cargo Features

| Feature | Default | Enables |
|---------|---------|---------|
| `sql-backend` | yes | SQLite and PostgreSQL object-registry repositories (`sqlx`, `plexspaces-db`) |
| `ddb-backend` | no | DynamoDB object-registry repository (`aws-sdk-dynamodb`, `aws-config`) |
| `test-support` | no | `TestServiceLocatorStub` for dependents' tests |

Without a backend feature, `create_repository_from_*` returns a storage error naming the
missing feature; `ObjectRegistryImpl` itself works with any `ObjectRegistryRepository`.

## Known Limitations

- **Actor groups**: ✅ Already implemented
- **Hot code swapping**: Not needed - use blue/green deployment
- **Stateless workers**: ✅ Implemented via elastic pool pattern
- **Distributed placement**: Currently random, planned intelligent placement

## Performance Internals

### Cooperative Scheduling

Each actor loop processes at most **32 consecutive messages** before yielding to the Tokio scheduler (`tokio::task::yield_now()`). This prevents message-burst actors from starving neighbors on the same worker thread — mirroring Erlang's reduction counting.

### Metric Handle Caching

`ActorHotMetrics` (`src/actor_instance/metrics.rs`) resolves a message type to a slot with one local hash lookup (no allocation) and reaches the cached `Counter`/`Histogram` handles by index. The first message of each type pays the registry lookup; later messages pay only the local lookup instead of a registry lookup per message. Which types may become labels is decided per metric scope (tenant and namespace) and shared by all its actors: the first 64 distinct types of the scope get their own series, later ones are counted under `other`, so the union over many actors cannot exceed 64 series per message metric. The routing handles (`plexspaces_actor_messages_routed_total`, tell/ask outcomes) are labelled by the tenant and the target actor's namespace; only scopes with a registered actor get their own series (at most 2048), traffic for any other scope is counted under `other`.

### Message Path

The message loop clones each message once (for the handler), takes no lock to record activity (atomic timestamp), and skips the facet before/after/error hooks when no facet is attached. An `ActorInstance` is 200 bytes on 64-bit targets; a unit test caps it at 208 bytes.

### TracingGate — Runtime Tracing Toggle

The `TracingGate` trait (`crates/actor/src/tracing_gate.rs`) decouples tracing decisions from the actor hot path:

```rust
pub trait TracingGate: Send + Sync {
    fn is_enabled(&self, actor_type: &str, actor_id: &str) -> bool;
}
```

`ServiceLocator::get_tracing_gate()` returns `None` by default (all actors use `Dispatch::none()` — zero overhead). When `TracingControlServiceImpl` is registered, operators can enable tracing per actor type or ID at runtime without restarting the node.

**Note**: the dispatcher is chosen once at actor spawn. Changes take effect only for newly spawned actors.

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Detailed Design - Actors](../../docs/detailed-design.md#actors) - Comprehensive actor documentation
- [Performance Internals](../../docs/detailed-design.md#performance-internals) - Optimization details
- [Getting Started Guide](../../docs/getting-started.md) - Quick start with actors
- Implementation: `crates/actor/src/`
- Tests: `crates/actor/src/actor_instance/tests/` (actor instance), `crates/actor/tests/` (integration)
- Proto definitions: `proto/plexspaces/v1/actors/actor_runtime.proto`

## gRPC compression

`grpc_compression::GrpcCompression` turns `runtime.grpc.compression` into tonic settings; the `grpc_server!` and `grpc_client!` macros apply them to generated servers and to clients built on a `NodeChannel` from `GrpcConnectionManager`. See [Installation: gRPC compression](../../docs/installation.md#grpc-compression).
