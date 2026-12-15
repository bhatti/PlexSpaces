# PlexSpaces Security Guide

## Overview

PlexSpaces provides comprehensive security features for production deployments, including:

- **Node-to-Node Authentication**: a short-lived node token (a JWT signed with the cluster JWT key) that is sent only over TLS, or to configured seed nodes when plaintext is explicitly allowed
- **User API Authentication**: JWT-based authentication for the HTTP and gRPC APIs, with a per-method access policy on gRPC
- **Inbound TLS and mutual TLS are opt-in**: `runtime.security.mtls.inbound_tls` (`off` by default, `tls`, `mtls`) makes the node terminate TLS itself (see "Node-to-Node Authentication"); a client certificate is verified against the CA but is never a source of identity or tenant
- **Tenant Isolation**: Mandatory tenant isolation for all operations
- **Security Validation**: Automatic validation that secrets are not hardcoded in config files

## Security Architecture

### Defense in Depth

PlexSpaces uses multiple layers of security to prevent unauthorized access:

1. **Transport Layer Security**: outbound node-to-node TLS (CA-verified peers) enabled by `runtime.security.mtls.enable_mtls` with paths from the config or `PLEXSPACES_MTLS_*`, or the node's own `inbound_tls`, or a TLS-terminating proxy or mesh; the node token is never sent over plaintext unless explicitly allowed
2. **Authentication (JWT)**: Verifies user identity and extracts tenant context
3. **Authorization (Tenant Isolation)**: Enforces data access boundaries
4. **Query Filtering**: Database-level enforcement of tenant boundaries
5. **Method access policy**: every gRPC method is classified (member, tenant admin, system only, node internal, node delegated); unlisted methods are denied
6. **Request Context**: Propagates security context through the entire call chain

### Authentication vs Authorization

- **Authentication (AuthN)**: Verifies identity (who you are)
  - Node-to-node: node token (JWT) over TLS
  - User APIs: JWT tokens
- **Authorization (AuthZ)**: Verifies permissions (what you can do)
  - Tenant isolation enforced at repository/service layer
  - All queries filtered by tenant_id
  - gRPC method policy table (`node::grpc_auth`): member, tenant-admin and system-only methods

### Link, monitor, unlink, demonitor

These operations use the caller’s **`RequestContext`** (JWT-derived tenant when auth is enabled, namespace from the request boundary).

- **Operands.** Both operands must be in the caller's **own** namespace (`LinkMonitorDenied`); the grant extras of a WASM application never apply, because a link or monitor lets a termination signal reach the operand, while the grant covers sends only. The check depends on names only, so an existing and a missing actor look alike, and it runs at the origin for local and remote operands before anything is forwarded (rejected: checking remote operands on the peer only, since a foreign node would then see the attempt). On each node, **`ActorRegistry::validate_link_monitor_operand_scope`** also runs for operands **hosted on that node**: when **auth is enabled**, the actor must appear under **`(tenant_id, namespace, actor_id)`** in the local registry (live sender or registered index entry). This is **orthogonal** to **`ActorVisibility`** (**`ActorRef::tell` / `ask`**).
- **The remote half of a link.** The origin records its local half and sends the peer's half on the internal `PeerLinkActor` / `PeerUnlinkActor` RPCs, which carry the same request messages as `LinkActor` / `UnlinkActor`. Their method policy is no user token with a delegated node call only (`node::grpc_auth`; the namespace gate checks the handler like the one of `LinkActor`), so only another node forwarding for a tenant reaches them: a user token, an admin's included, and an internal node call are refused, because the handler needs the tenant of the call. The receiver applies only its local half (`link_from_peer` / `unlink_from_peer`) and never calls back; it must own the named actor, and it records the half under the delegated tenant of the call only (a context without a tenant is refused). Rationale: the peer's own `link` would forward an echo to the origin, so one call would become two crossing calls. Rejected: a flag on the user-facing `LinkActor` / `UnlinkActor` (a tenant could set it and skip the forwarding and the origin's checks). The receiver runs the same operand authorization as for a normal link. When the peer refuses, the origin undoes only what its own call created, and the peer's error is the one returned. The peer side is idempotent, so a repeated link repairs a lost half. With two remote operands the undo after a refusal by the second peer is unconditional (a peer does not say whether its half was new; the peer side is idempotent), and an unlink of two remote operands has no restore after a refusal by the second peer, because re-adding a half the peer never held would leave a one-sided link: a retry finishes the unlink.
- **Concurrent calls.** A per-pair in-flight guard (tenant plus the two actor ids) refuses a second link or unlink of the same pair while one is in flight with `ABORTED` (retryable), so two calls never record or roll back each other's halves. The peer halves take the same guard, so two nodes that link the same pair at the same moment each refuse the other's peer half with `ABORTED` and both origins fail; a retry is the caller's choice, and symmetric retries without a delay can collide again (a livelock is possible). An actor has at most `MAX_LINKS_PER_ACTOR` (1,000) links; the 1,001st is refused with `RESOURCE_EXHAUSTED`, and a link of an actor to itself with `INVALID_ARGUMENT`.
- **Down and exit signals from peers.** `NotifyActorDown` accepts a link EXIT only when the receiving node holds a link between the two actors, and a monitor DOWN only for a monitor this node issued: the origin records each remote monitor (watcher, target, reference) in a table bounded per watcher, and a DOWN consumes its entry once. Rejected: trusting any authenticated peer (a forged `__EXIT__` or `__DOWN__` would kill or confuse an actor of the namespace). The table entry is dropped on demonitor and when the watcher stops. The origin announces a remote monitor before it makes the call, so each announced call accepts at most one DOWN that overtakes its reply for the same watcher and target (the peer chooses the reference, so the call cannot know it yet; a second DOWN, or one with a reference already accepted, is refused), the reply of a call that a DOWN already answered records nothing, whatever reference it carries, and the accepted DOWNs never exceed the announced calls; an announcement counts against the same per-watcher bound. A `demonitor` removes the recorded entry only and never takes part in the DOWN window; a reply that arrives after its watcher stopped records nothing. The watcher must be a registered actor of this node (`LinkMonitorDenied` otherwise). A DOWN with any reference consumes one in-flight call, so the DOWNs accepted for a watcher and target never exceed the in-flight calls; a duplicate of an already consumed reference can still be accepted once per other in-flight call (that is the bound), and because the peer chooses the reference a stale table entry is possible but bounded by the per-watcher cap. A detached task owns the remote `monitor_actor` call and closes its announcement, so a caller that drops the `monitor()` future leaves no monitor on the peer: when the peer's reply arrives and the caller is gone, the task records nothing and sends a demonitor with the reference it received (otherwise it hands the reply back and the entry is recorded). Rejected: a caller-chosen reference in `MonitorActorRequest` (a proto change for one cancellation case) and leaving the monitor on the peer until the target or the watcher stops (an orphan monitor that nobody can name). The task is bounded by the announcement and watcher limits above and in time: the call is aborted after 10 seconds (`REMOTE_MONITOR_TIMEOUT`; the transport has only a connect timeout) and a panic in it fails the call, both closing the announcement and giving the caller the fixed remote hop error. A monitor a peer set just before a timeout stays on the peer until its target or the watcher stops (the reference never reached this node). The recorded-monitor table is behind a std mutex, so announcing, closing and recording a monitor (and consuming it on a DOWN) are sync steps with no await between taking the announcement and recording the monitor: a task cancelled at runtime shutdown can never leave an announcement taken but unrecorded. Rejected: an async lock with a documented shutdown window (a cancelled close would leave a permanent announcement that counts against the watcher's bound).

- **Shard-group stops (`CreateShardGroup`, `DeleteShardGroup`).**
  - A shard of another node is stopped through that node's `DeleteActor`, which admits a delegated node call (same policy as `SpawnActor`) and still authorizes the tenant and namespace of the delegated context; rejected: a dedicated peer-delete RPC (a second path to maintain for the same check).
  - Each stop, remote or on this node, is bounded by one 10 second limit (`SHARD_STOP_TIMEOUT`), so a peer that accepts the connection but never answers cannot hold the call.
  - A stop on this node runs in a task of its own: past the limit it is reported as not stopped but is not cancelled.
  - There is at most one stop in flight per actor and tenant on a node: a retry waits on that stop and reports its result instead of starting another detached task, and the entry is removed by the task itself when it ends (finished or panicked), so the map never exceeds the shards of the node. Rejected: letting each retry of a hung stop start its own task (the tasks pile up for as long as the stop hangs).
  - An actor the node does not know counts as stopped (the factory answers a typed `ActorNotFound`, `DeleteActor` maps it to `NOT_FOUND`), so a guest that stopped a shard itself, a second concurrent delete or a retry does not wedge the delete.
  - A remote `NOT_FOUND` counts as stopped on the peer's word: a peer that holds the node token chooses what the group names and can make a delete succeed while shards run, the same accepted trust as the forged-tenant delegated calls below.
  - The shards of a node that the node registry no longer lists (dead, left or never registered; the registry the `FROM_REGISTRY` placement reads) count as stopped without a call, so a dead node cannot keep a group in `STOPPING` forever; a node that is still listed but does not answer keeps the group `STOPPING` until it does, and  an unreadable registry makes every node be dialed.
  - Known limit: a node that is alive but missing from the listing (partitioned, suspect, slow heartbeat, no cluster label) counts as stopped too, so its shards can be orphaned. Rejected: requiring N consecutive absences or an explicit dead state (more state to keep per node).
  - Rejected: an explicit force-delete flag (a proto change and a way to orphan running shards on purpose) and leaving it to an operator path only (the group could not be deleted through the API).
  - The nodes of a group are stopped concurrently; after one failure or timeout on a node the node's remaining shards are not tried and count as not stopped.
  - A `DeleteShardGroup` that leaves shards running answers `UNAVAILABLE` with one fixed text and keeps the group in state `STOPPING` with its whole original shard list (the list is never shrunk, so no index shifts).
  - The group turns `STOPPING` and its TaskRouter registration is removed at every delete attempt (idempotent, so a dropped first attempt cannot leave the group routable).
  - While the group is `STOPPING` every operation except delete (get, send to shard, partition-key routing, broadcast, reduce, all-reduce, barrier, map, scatter-gather, bulk update, and a create of the same id) answers `FAILED_PRECONDITION` with one fixed text, and a listing shows the group with its state and no shard ids.
  - A retry stops what still runs and removes the group. Rejected: serving the group with per-shard running flags, and best effort or removal of the group (the running shards would then have nothing that names them).
  - The namespace purge on undeploy uses the same stop (local and remote, bounded), logs each shard that could not be stopped at warn with the group and shard ids, and still removes the groups: the namespace is being destroyed; rejected: failing the undeploy.
  - `DeleteActor` admits a delegated call, so a peer that holds the node token can stop an actor of any tenant by forging the tenant header: accepted peer trust, the same as delegated `SpawnActor` and `SendMessage`.
  - A failed create stops what it can, logs each failure at warn and returns the spawn error.
  - A `create_shard_group` future dropped by the caller mid-spawn releases the group key but stops no shards, because a destructor cannot await a stop.
- **Monitor references and caps.** A WASM host's monitor reference is a counter owned by the sender and unique across actors; the mapping is removed only after the remote demonitor succeeded, and all of an actor's references are purged when the actor terminates. A watcher monitors at most 1,000 targets (`MAX_MONITORED_TARGETS_PER_WATCHER`) and a target has at most 1,000 watchers (`MAX_WATCHERS_PER_TARGET`); registering the same watch twice keeps one entry. The limits keep a guest from growing the tables without bound; rejected: no cap (memory grows with every call).

**Remote hop errors.** Every caller, admins included, gets the fixed text `Send failed: remote node is unavailable` on every failed remote hop: tell, ask, link, unlink, monitor, demonitor, the gRPC send and ask routing (an ask the peer answered with `success = false` included: its `error_message` is never passed on) always with the code `INTERNAL`, also when the peer itself refused the call (a peer's code or text could carry remote detail), the shard-group create hops, the supervision hops and an unknown node. Rationale: the transport text names which node ids exist and which are reachable, an oracle for probing the cluster; the detail is logged at debug level. Rejected: a text that depends on the caller (the status mapping has no caller context, and an admin branch would only be a second text to keep in step). One function, `ActorRegistry::remote_hop_error`, builds the error and the gRPC layer maps it with `From<ActorRegistryError> for Status`. The same mapping answers the variants that carry internal detail (`RegistrationFailed`, `LookupFailed`, `UnregistrationFailed`, `SendFailed`, `DependencyUnavailable`) with `INTERNAL` and a fixed text for every caller; the detail is logged at debug level (a listen URL or a store error would otherwise reach the client).

### Tenant Isolation

Tenant isolation is **mandatory** in PlexSpaces. All operations require a `tenant_id`:

- **RequestContext**: Go-style context carries tenant_id and namespace through call chain
- **Repository Pattern**: All repository methods require RequestContext
- **Service Layer**: All service methods require RequestContext
- **SQL Queries**: All queries automatically filter by tenant_id and namespace

**Spawning for another tenant**: the caller's tenant is authoritative. A spec that names a tenant other than the caller's is refused with gRPC `PermissionDenied` ("Tenant isolation violation") by `ActorServiceImpl::refuse_other_tenant`, before the ActorFactory is reached; an empty spec tenant inherits the caller's. `SpawnActors` (batch) uses the same function and fails the offending request (its result carries `success = false` and the message; nothing is spawned). The factory repeats the check as defence in depth and runs it before the behavior is created, so a refused spec never instantiates a behavior (possibly a WASM module). Rejected alternatives: leaving it to the factory (a generic `Internal` error that looks like a server fault), and overwriting the tenant with the caller's (it hid the request). Tests: `crates/services/tests/actor_service/actor_service_spawn_tests.rs`.

### Multi-tenancy Architecture

PlexSpaces implements a **two-level isolation model**:

1. **Tenant-id** (Primary isolation)
   - **Source of Truth**: the verified JWT (HTTP and gRPC). A client certificate never provides a tenant.
   - **Purpose**: Tenant-level data isolation
   - **When empty**: Only allowed when auth is disabled (`PLEXSPACES_DISABLE_AUTH=1`)
   
2. **Namespace** (scoping inside a tenant, authorized by the token's `namespaces` claim, see [Namespace authorization](#namespace-authorization))  
   - **Source of Truth**: Application (when actor is part of an app) or Actor (direct creation)
   - **Authorization**: a token reaches only the namespaces its `namespaces` claim lists (or all of its tenant's with `"*"`). The auth layers refuse a header or path namespace outside the claim, and the request context refuses any other source of a non-empty namespace (label). The actor, process-group, object-registry, application, key/value, tuple-space, workflow and scheduling services also check the body fields, embedded `ActorId`s, `application_id` and the empty namespace; the dashboard service, its HTTP routes and metrics visibility (`GetMetrics`, `/metrics`) filter or authorize per namespace too; the blob gRPC and REST servers authorize the namespace too (see "Blob namespace authorization" under [Namespace authorization](#namespace-authorization)). Deployed code is confined by the application's grant, not by the caller's claim, and the tenant, namespace and headers of the WIT `context` record a guest passes to host calls are ignored (the actor's host-set scope always applies) (see [Namespaces confine API callers and deployed code](#namespaces-confine-api-callers-and-deployed-code)). **A token without a `namespaces` claim reaches no namespace; mint it with one (CLI `jwt-create --namespaces`, API tokens, OIDC group mapping).**
   - **Purpose**: Allows tenants to create multiple environments (e.g., "production", "staging")
   - **Storage**: Stored in `ActorRef.namespace` and `Actor.namespace` proto field
   - **When empty**: Allowed (represents default namespace within tenant)

```
┌─────────────────────────────────────────────────────────────────┐
│                        Tenant A                                  │
│  ┌─────────────────────┐  ┌─────────────────────┐               │
│  │  Namespace: prod    │  │  Namespace: staging │               │
│  │  - App1             │  │  - App1 (test)      │               │
│  │  - App2             │  │  - App2 (test)      │               │
│  └─────────────────────┘  └─────────────────────┘               │
└─────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────┐
│                        Tenant B                                  │
│  ┌─────────────────────┐                                        │
│  │  Namespace: default │                                        │
│  │  - MyApp            │                                        │
│  └─────────────────────┘                                        │
└─────────────────────────────────────────────────────────────────┘
```

#### Namespace authorization

- **Claim**: `namespaces` on the JWT. Absent or empty means no namespace access (fail closed); `"*"` is the explicit "every namespace of the token's tenant"; a tenant admin is implicitly `"*"` for its own tenant only (an admin of another tenant reaches nothing there; only the system scope, an admin with an empty tenant, spans tenants).
- **Proto bounds**: a tenant slug (`Tenant.slug`) is 1 to 128 characters of `[A-Za-z0-9._-]`, and a namespace entry is `"*"` or 1 to 128 such characters; a list holds at most 64 entries (`buf.validate` on `User.allowed_namespaces`, `GetOrCreateByEmail`/`SetUserGrants`/`CreateApiToken` `namespaces`, `NamespaceList` and the middleware `namespaces` claim). A pattern cannot express the dots-only rule or the reserved names (`plexspaces-node`, `__other__`, `system`, `plexspaces`), so `plexspaces_common::scope_names` stays the authority and enforces both. The `buf.validate` annotations are the contract for clients and generated validators; the node enforces the rules in hand-written checks, not by running the annotations.
- **Tier 1, the auth layers**: the gRPC layer (`authenticate_user`, after the `x-namespace` syntax check and before any identity header is stamped), the HTTP middleware (`x-namespace` header and the `/api/v1/actors/{namespace}/{type}` path) and the blob REST router refuse a namespace outside the claim with `PermissionDenied` (gRPC) / `403` (HTTP) before any handler runs. The decision uses the token and the name alone, so a refusal is identical for an existing and a missing resource and never lists the allowed set; an actor path that does not parse as a target (`/api/v1/actors/b/ask` is type `ask` of namespace `b` to the router) is judged by its first segment, never skipped. Rejected: per-handler checks only, where one forgotten handler is an open door. An absent or empty `x-namespace` names no namespace and passes the layer (the services decide); a second `x-namespace` value is `InvalidArgument` on gRPC and refused with 403 on HTTP, and a non-text value is refused.
- **The stamped grant**: the layers stamp the trusted header `x-allowed-namespaces` from the verified claims, exactly `*` for an admin or a holder of `"*"`, otherwise the comma-joined entries (the entry charset has no comma), nothing for a token without namespaces. It is one of the identity headers: removed from every client request first (so a forged value never survives), stripped on public methods, never forwarded to a peer node, and withheld from actor messages.
- **The layer marker**: every request an auth layer processes carries the request extension `AuthLayerApplied { auth_enabled }` (defined once in `plexspaces_common::AuthLayerApplied`, because the blob servers do not depend on the actor crate; `plexspaces_actor` re-exports it next to `AuthenticatedNodeCall`; `AuthLayerApplied::new` stays `pub` because the auth layers insert it in production and the services of other crates stamp it in their tests, which a `pub(crate)` constructor cannot allow; rejected: a feature gate, which would need a second ungated constructor for the layers): the gRPC layer inserts it on the user, delegated, internal, public-method and authentication-off paths and removes any it finds on an arriving request first; the HTTP-to-gRPC bridges insert it on the in-process request they build, from the same switch the HTTP middleware used. Extensions never cross the wire. `request_context_from_grpc_request`, `request_context_from_grpc_call` and `authorized_request_context` read it together with the node's own switch (the stricter wins): on a node that authenticates, a request **without** the marker skipped the layer and is not authenticated (`Unauthenticated`, whatever identity headers it carries); on a node with authentication off nothing needs proving, so an in-process caller needs no marker. A service without a service locator (the scheduler) reads only the marker, through `authorized_context_from_metadata(metadata, extensions, labels, fallback, prefix)`, which reads the marker itself so no caller can forget the rule, and a request without it is `Unauthenticated` there. `DeployApplication` decides "API deployment" by the marker (a request the layer processed) and not by the presence of identity headers: an API deployment belongs to the tenant of the verified context (the no-auth tenant on a node without authentication), while a startup or file-copy deploy runs in process without the marker, ignores any identity header it carries and takes its tenant from the operator's `app-config.toml`. Decision: one marker on the request instead of an `auth_enabled` constructor parameter per service (each copy could be wired wrongly, and a flag cannot tell a layer-processed request from a bypassing one). Rejected alternative: an identity header (a client could forge it unless every layer strips it). The dashboard's HTTP handlers build every in-process request with one function (`dashboard_request`) that forwards the identity headers and inserts the marker from the same switch the HTTP middleware used, and the dashboard service builds its caller from the marker like every other service (a request without it is `Unauthenticated`); the metrics service reads only the marker, as the scheduler does.
- **Tier 2, the request context**: `RequestContext` carries `allowed_namespaces` (proto field 12). `request_context_from_grpc_metadata` reads the header once per request (a second value is refused; **absent or empty means no namespaces**, so a request that skipped the layer fails closed) and `RequestContext::from_auth` validates the final non-empty namespace, whichever source it came from (header or the client's `namespace` label), so a label cannot reach a namespace the header could not. `RequestContext::authorize_namespace(&str)` is the one decision: contexts without authentication (`auth_enabled == false`, auth-off nodes, tests, the WASM host built at deploy) and the system scope are unrestricted; an admin reaches every namespace of its own tenant including the empty one; a held `"*"` (a wildcard token, or a delegated node call, which carries it) reaches every namespace **including the empty one**, like an admin; any other caller needs a non-empty namespace that is listed, so a token without `"*"` and without the admin flag is refused for an unnamed namespace. One pure rule, `plexspaces_common::namespace_grant_covers`, serves both `JwtClaims::allows_namespace` and the context, so claim and context cannot drift; `plexspaces_common::namespaces_grant_lists` is the same rule as a set for queries that filter by namespaces (`None` when the grant may name the empty namespace, otherwise the non-empty entries, possibly none). An empty namespace builds a context (many methods name none); a service that must refuse it for a restricted caller says so through `authorize_namespace("")`. Refusals are `RequestContextError::NamespaceNotAllowed`, which services map to `PermissionDenied` with `plexspaces_actor::request_context_status(&error, FallbackStatus, prefix)` (the enum picks the status of the non-denial failures, `InvalidArgument` or `Unauthenticated`, each service keeping its own).
- **Derived contexts keep the grant**: work that runs in another namespace than the caller's own (routing a message, stopping an actor, a dashboard action) uses `RequestContext::derive_in_namespace(ns)`: it authorizes `ns` with `authorize_namespace`, then returns a copy of the caller's context in `ns` that **keeps `auth_enabled` and the grant**, so the derived work stays restricted. Building the derived context with `RequestContext::new_without_auth(tenant, ns)` instead would make it unrestricted (`authorize_namespace` on such a context always succeeds), which is the bypass this method exists to prevent. Request-handling code does not use `new_without_auth` for work derived from a caller. A canonical actor id named in an HTTP ask/tell/stop path must be in a namespace the caller reaches; the HTTP edge additionally refuses a decoded path segment that contains `/` (a canonical id smuggled through `%2F%2F`), and an actor id of another namespace than the request path is refused for stop.
- **Building the context**: `RequestContext::from_auth(skeleton, auth_enabled, default_tenant_id)` takes the identity as a proto `RequestContext` skeleton (its `tenant_id`, `namespace`, `user_id`, `admin`, `allowed_namespaces` and `headers` are used; request id, timestamp and the internal flag are filled fresh) plus the node's authentication state. A `x-namespace` header that is present but not readable as text is refused (`NamespaceNotAllowed`), never replaced by the client's label.
- **Node-to-node**: a `delegated` node call (the origin node already authorized its client) is stamped `x-allowed-namespaces: *` by the receiving layer after any forged value is removed, because services read metadata and cannot see the layer's `AuthenticatedNodeCall` proof. **Trust model**: the tenant of a delegated call is the one the calling node states in `x-tenant-id` (validated as a tenant name), not one bound by the node token, so any node that holds the cluster key may act in any tenant and any namespace through this stamp; node tokens are cluster-internal credentials. The layer stamps the wildcard grant itself, after replacing the forged value, because services that read metadata only cannot see the `AuthenticatedNodeCall` proof; rejected: every such service reading the extension. An `internal` call is the system scope and carries no grant. `apply_request_context_to_grpc_metadata` never sends the grant.
- **HTTP-to-gRPC bridges** (actor routes, deploy, node list, WebSocket frames, dashboard) call the services in process and so skip the gRPC layer. They forward the verified identity (tenant, user id, admin flag, allowed namespaces) and the request's `x-namespace` with one shared, validating helper, `plexspaces_grpc_middleware::jwt::forward_identity` (the namespace must be text and a valid namespace name; anything else is not forwarded); a WebSocket session keeps the identity of its upgrade request. Roles and groups are not forwarded. The one builder of those requests, `scoped_grpc_request`, also inserts the layer marker (above) from the node's authentication switch.
- **Header entries are re-validated** when claims become the stamp: an entry that is not a valid namespace name or `"*"` (for example `a,*`, which would otherwise smuggle a second entry through the comma join) is dropped, and the reader skips such entries too.
- **gRPC `CreateApiToken`** caps a token at the minter's grant read from the request context (`allowed_namespaces`), completing the minter cap above.
- **Exposure (what is and is not enforced)**. Enforced: the header and path checks of tier 1 on every gRPC and HTTP surface; the final non-empty namespace of every context built from request metadata (header or label); the **ActorService** and the **ProcessGroup** service in full: every implemented method (`GetActor`, `ListActors`, `CheckActorExists` and `StreamMessages` are `Unimplemented` stubs that read no namespace) builds its context through one chokepoint that authorizes the final context namespace, so a caller without `"*"` or the admin flag is refused an **empty** namespace (a restricted token must send `x-namespace`), and every other namespace a request names is authorized against the caller's grant before any side effect: the `namespace` of `SpawnActor`, `SpawnActors` (every request of a batch is authorized before any is spawned, so a refused batch spawns nothing; rejected: per-request failures in the response, because the requests before the refused one would already have spawned), `SendMessage`, `AskReply` and `DeleteActor`, a canonical actor id in `identity.name`, in `actor_type` and in `DeleteActor.actor_id`, every id of `GetActorStates`, the operands of `LinkActor`, `UnlinkActor`, `MonitorActor`, `DemonitorActor` and `NotifyActorDown` (checked before the registry's own operand scope rule, which only looks at local operands), the canonical member id of `JoinGroup`/`LeaveGroup`, and the `sender_id` and `reply_to` of every user-sent message (`SendMessage`, `AskReply` and the messages of the shard-group RPCs, authorized before routing because an actor replies to them with an unrestricted context). A name free of `//`, `::` and `@` is a bare name and names no namespace; a name that contains one of them but is not a valid canonical actor id is `InvalidArgument` (fail closed). The ProcessGroup service rejects a request body `namespace` that differs from the context namespace (`InvalidArgument`) and group names that are empty, longer than 255 characters, contain a control or Unicode format character (bidirectional overrides, zero-width characters) or have a `:member` segment (the substring `:member:`, or a name ending in `:member`), because storage keys are `tenant:{tenant_id}:group:{name}[:member:{id}]` and only such a name can collide with a member key; any other `:` (`channel:{id}`, `user-session:{id}`) is allowed, since deployed guests use it, and refusing every `:` was rejected as it prevents nothing more. The rule lives in the registry's key builders, so every operation on every entry point (gRPC, the WASM host, the channel backend, the facets) obeys it, `delete_group("g:member:A")` included; the gRPC service checks it first for a clean `InvalidArgument`. The REST verb `POST /api/v1/process-groups/{group_name}:publish` takes the verb after the last `:` of the last path segment, so it is unambiguous for names with `:`; `DELETE /api/v1/process-groups/{group_name}` needs such a name percent-encoded (`%3A`). The shared helpers (`authorize`, `authorize_embedded`, `derive`, `authorized_request_context`) live in `plexspaces_actor::grpc_request_context`. The refusal is `PermissionDenied` with the one fixed message, identical for an existing and a missing target, and never lists the grant. The process-group registry of the actor crate applies the same rule to its own context and member ids and works on the caller's context instead of an unrestricted copy. Also enforced: HTTP ask, tell and stop of an actor; the dashboard actor stop; WebSocket `tell`/`ask` frames (they reach the ActorService through the bridge with the identity of the session's token). Also enforced, with the same fixed refusal and the same guarantee that nothing is touched first:
  - the **object registry**: `Register`, `Unregister`, `Lookup`, `Heartbeat` and `BatchHeartbeat` (the caller context is built once; every entry of a batch is authorized and derived from it before any is applied) authorize the namespace they name (the caller's header, else the body field; a body namespace that differs from the header is authorized too) and the namespace of an object id **that parses as a canonical actor id**, and refuse an empty namespace for a caller without `"*"` or admin. Registry ids are arbitrary strings (`worker@host`) and the registry keys by the context's namespace and never routes by an embedded one, so an id that does not parse names no namespace and is not refused; the strict rule above (`authorize_embedded`) stays for actor routing, where a lenient parser downstream could route such a name (`authorize_if_canonical` is the registry's rule). `Discover` and `ListObjectTypes` are tenant-wide reads: a **named** namespace is authorized like a point operation, an **empty** one is **filtered** to the namespaces the caller's grant lists, in the storage query itself (`DiscoverOptions.namespaces`, every backend), so pages, `has_more` and counts stay exact. The scope is typed: `None` filters nothing and `Some(empty)` (a token with no grant) matches no row, answered by every backend with an empty result without querying, so a caller allowed nothing fails closed by construction. A page token carries only a position, so one reused under another grant continues in that grant's own filtered view and shows nothing outside it.
  - the **application service**: `application_id` is a namespace (an application's actors, journal state and registrations live in the namespace of that name, and undeploy purges it), so `DeployApplication`, `UndeployApplication` and `GetApplicationStatus` authorize it before anything is read or changed, and the undeploy cleanup runs in a context derived from the caller's (it keeps the grant). `DeployApplication` scopes the module to the application id, not to the caller's possibly empty namespace. `UndeployApplication` also stops the running dependents of the application (other application names, hence other namespaces): it authorizes every dependent it would stop (`ApplicationManagerImpl::stop_plan`, read-only) **before anything is stopped** and refuses the whole undeploy if one is outside the caller's grant. `ListApplications` filters the rows to the applications whose name the grant reaches.
  - the **key/value**, **tuple space**, **workflow** and **pool** services take their scope from the request context alone; their one chokepoint authorizes the context's final namespace, so a caller without `"*"` or admin is refused an empty namespace there as well. A refused workflow mutation stores no definition and starts no execution.
  - the **scheduler** (`ScheduleActor`, `GetSchedulingStatus`) builds the caller's context from the request (the layer marker above), authorizes the final namespace **before it validates the body or stores anything**, and keeps the grant in the context it stores under. A scheduling request is keyed by `(tenant_id, namespace, request_id)`: the client-chosen id is unique per tenant and namespace, so another tenant's id is never a duplicate and cannot be probed; a duplicate in the caller's own scope is `ALREADY_EXISTS` with the fixed text `Request <id> already exists` and no backend text.
  - the **dashboard service** (gRPC and HTTP, the same code): the service builds one caller context per request from the metadata and the layer marker, and every view either **filters** its rows to the namespaces the caller may see or **authorizes** the one namespace it reads. Tenant-wide lists filter: `GetApplications` and `GetObjects` push the allowed set into the registry query (`DiscoverOptions.namespaces`, so pages and offsets count only visible rows), `GetActors` skips actors of other namespaces, and the actor counts of `GetSummary` and `GetNodeDashboard` count only visible namespaces. A **named** namespace (the `namespace` field or query parameter of the application, actor and object lists) is authorized first and is `PermissionDenied` (HTTP 403), never an empty list. Point views take the namespace the request body names, else the caller's `x-namespace`, and authorize it before anything is read or forwarded: `GetKeyValues`, `GetTupleSpaces` (the shared `default` space when none is named, authorized like any other), `GetBlobs`, `GetBlobPresignedUrl` and `GetWorkflows`, so a restricted token that names no namespace is refused there like every point operation. An application row is matched by the namespace of its **registry registration**, which need not equal the application name (the proto field `ApplicationInfo.namespace`, shown by the dashboard JSON and detail page), and its figures sum only the series labelled with its tenant **and** namespace. The node-wide shard counters of an actor row are shown in the system scope only. The service links are for **tenant administrators only** (`caller.is_admin()`; every caller of a node without authentication holds it): a member gets `PermissionDenied` (403), also for the list forwarded to a peer, because a link names an outbound endpoint and its policy, which is configuration of the tenant and not data a member works with (rejected: showing members the allow-listed view). They come from the live catalog only (`ServiceLinkAccess::list_links`, the same visibility rule as `ListServiceLinks`: the allow-listed view below); there is no fallback to the static configuration, which carries the credential-bearing fields and every tenant's allow-list. Reads forwarded to a peer node travel as **delegated** calls, which carry the wildcard grant, so the peer would answer a tenant-wide query with the whole tenant: a point read is authorized before it is forwarded, a forwarded **object listing** asks the peer for one namespace at a time (one `Discover` per namespace the caller may list, at most the grant cap of 64, following each answer's page token until the page and one look-ahead row are in hand, merged in namespace order which is the registry's order), so its pages and `has_next` are exact and count only rows the caller may see, and the rows of a tenant-wide metric answer are filtered again on the forwarding node for the caller. Forwarded object rows have the same shape as local ones: no metadata, and no `node_id` or `grpc_address` below the system scope (cluster topology). A failed peer call reaches the caller as a fixed message naming the operation (`Remote blob list failed`, ...); the peer's own message, which can carry addresses or another tenant's names, goes to the log only. Rejected alternative: forwarding the caller's grant to the peer (the delegated call is the one trusted channel between nodes). HTTP handlers map a refusal to 403 and a missing identity to 401, not to a server error (the table is [below](#http-status-of-a-failed-grpc-call)).
  - **A node without authentication serves everything.** There is no tenant identity to protect, so the lists and metrics of the dashboard use the system scope (every tenant, every namespace, every series), while the point views (key/value, tuple spaces, blobs and workflows, and the dashboard actor stop) act in the no-auth tenant `default`, which is the tenant every store of such a node uses for a request that names none; the blob list, the presigned link and the HTTP blob download share one scope function (`blob_scope`), so they agree. A request that names a tenant is that tenant's administrator. Rejected alternative: failing the point views on such a node (the stores are keyed by an exact tenant, and the node is meant to be usable without credentials).
  - **Listings report whether they count.** `PageResponse.total_size_known` is false for a listing that pages with a look-ahead instead of counting (the object registry, the blob store); `total_size` is then 0 and `has_next` is still exact, and the dashboard shows "N+ shown" instead of a total.
  - **metrics visibility** is one rule (`MetricsVisibility`) shared by `MetricsService.GetMetrics`, the dashboard metric views and `GET /metrics`: the whole recorder for the system scope, the caller's tenant for a caller who may name the empty namespace (an admin, a holder of `"*"`), and for a token whose grant lists namespaces only that tenant's series labelled with one of them **plus the tenant's user series** (`RecordMetric`, which carry no namespace label). Any other series of the tenant without a namespace label is hidden, because it may aggregate namespaces the token was not granted; a token with no grant sees only the user series. A `namespace` (or `label_filter["namespace"]`) the grant does not list is `PermissionDenied`, not an empty answer. `GetMetrics` reads whether the layer authenticates from the request's own marker (the service has no constructor flag): a request without the marker is `Unauthenticated`, and when the layer did not authenticate (a node without authentication) the caller sees every series, like `GET /metrics` and the dashboard on such a node; a delegated peer call carries the wildcard and so receives the whole tenant, which the forwarding dashboard filters for its own caller. A token without a tenant has no visibility (`/metrics` answers 401 for it). The `plexspaces_user_` prefix is reserved for the series tenants record through `RecordMetric` (the restricted views show them to the whole tenant), so no framework series uses it and a test fails if one does (the grant-change counter is `plexspaces_auth_grants_changed_total`).
  - **Not namespace-scoped, with the reason**:
    - `MetricsService` `RecordActorActivation`, `RecordChannelMetrics` and `RecordMessageRouting` are system-only. `RecordMetric` is `Member` and **tenant-wide**: the series carries the tenant label and no namespace label (the label is reserved), so a restricted token can create or overwrite a user series that the other namespaces of its tenant see (and that every token of the tenant reads back, whatever its grant).
    - `NodeService` is system-only except `GetHealth`, which reads no tenant data (authorizing a namespace there would only break the health probes of restricted tokens).
    - `SystemService` and `TracingControlService` hold node-wide state and no tenant data.
    - `ServiceLinkService` is node-wide outbound configuration. Adding and removing links is system-only; `GetServiceLink` and `ListServiceLinks` are `TenantAdmin` and no namespace is checked. A link is shared by every tenant, so every reader but the system scope (and a node without authentication) sees only an **allow-listed view** of it: `name`, `transport`, `base_url` with any userinfo and query stripped, `publish_to_registry`, `policy_template` and `allowed_tenants` reduced to the caller's own tenant (an empty list stays empty, meaning every tenant; a list that names the caller's tenant becomes just that tenant). Every other field (`default_headers`, `api_key_header_name`, `api_key_env_var`, `bearer_token_env_var`, and any field added later) is hidden by construction: the view is built by an exhaustive destructuring of the stored link, so a new field stops compiling until it is classified, and is never copied by default. Rejected alternative: clearing the credential fields of a copy (a deny-list shows a new sensitive field by default). The same rule serves the gRPC reads and the dashboard (which shows links to tenant administrators only), and the registry holds no secret in `base_url`: `AddServiceLink` and the configuration load refuse a userinfo, a query or a fragment in it. A link the caller's tenant may not use reads as absent (`NotFound` on get, omitted from a list), because an empty list would claim "every tenant" and any other value would be false; for the same reason a deploy that requires a link the node lacks and one that requires a link the tenant may not use get one identical error.
    - `WasmRuntimeService` reads no tenant or namespace.
    - `UserService` is tenant-scoped (accounts and tokens); the namespaces a token may hold are capped when it is issued.
  - **The blob gRPC and REST servers** authorize the request's namespace at one chokepoint (see "Blob namespace authorization" below); the empty namespace is a scope of its own that only a wildcard grant or an admin may name.
  - **The generic layer lets the empty namespace through**: an absent or empty `x-namespace` names no namespace and passes tier 1 (many methods name none). A service that must refuse it for a restricted caller does so with `authorize_namespace("")`; every service listed as enforced above does, and a service not listed does not.
  - **CLI**: `plexspaces invoke` sends no `x-namespace` header, so a token without `"*"` and without the admin flag is refused by the services above (an empty namespace is not allowed for it).
- **Failed-authentication limiter**: per node and per client address; see "Failed-auth limiter" below.

#### Namespaces confine API callers and deployed code

The `namespaces` claim limits what an **API caller** may do; the **grant** of an application limits what its **deployed code** (WASM guests) may do. The grant is the application's own namespace plus the explicit names in `ApplicationSpec.allowed_namespaces` (never `*`, never another tenant). It travels as one typed value, `AppGrant { allowed_service_links, allowed_namespaces }`, from the spec to the host that runs the guest.

- Every host of guest code (the WASM host functions, the simple and component hosts, the application's message sender) builds its context with the one constructor `RequestContext::deployed_code(tenant, namespace, extras)`: `auth_enabled` is true whatever the node's auth mode, the context is neither admin nor internal, and it holds the grant. `authorize_namespace` and `derive_in_namespace` therefore restrict spawn, process groups and every other call that derives a context from it.
- Messaging is checked on the SENDER side, before the local or the remote hop: `ActorRegistry::tell` and `ask_with_sender`, and `ActorRef` sends, refuse a target outside the grant with `NamespaceNotAllowed` (PERMISSION_DENIED, one fixed message, identical for an existing and a missing target, so there is no existence oracle). Link, unlink, monitor and demonitor authorize every operand, local or remote, at the origin before anything is forwarded; the existing local-operand scope check (own namespace, registered under `auth_enabled`) still applies on top.
- A message that claims a `sender_id` outside the grant is refused at the origin too. `send_reply` stays unrestricted because a reply goes to the caller that already addressed the actor, and the origin check is what stops a guest from steering a reply into a foreign namespace by forging `sender`.

**Who may grant what.** `allowed_namespaces` is explicit names only: `*`, an empty name and an invalid name (checked with the one namespace rule of `plexspaces_common::scope_names`) are rejected, at most 64 are accepted, and they are namespaces of the application's OWN tenant (the grant never names a tenant; the tenant of an API deploy is the token's, whatever the spec says). The extras apply to sends and spawns; links and monitors stay in the application's own namespace. Two paths set it: (1) an API deploy (gRPC `DeployApplication`, the HTTP deploy route): every extra must be covered by the DEPLOYER's own grant (`authorize_namespace`), else `PERMISSION_DENIED` (HTTP 403) before anything is registered, so a deployer cannot give code more reach than it has; (2) an operator-owned spec (apps directory, release YAML): any namespace of the application's tenant, syntax-only validation, built under a system-scope context. The deployer's grant is checked at API deploy time only, not at restart or when the deployer's token is later revoked (a saved spec restarts under the operator path). The grant covers SENDS and spawns only: a link or monitor operand, local or remote, must be in the caller's own namespace (the check runs at the origin, before any hop), and a link the peer refuses is rolled back locally. The grant is stored in the spec and persisted (`allowed_namespaces` in the saved `application-spec.toml`, loaded by the same key). A guest whose send, spawn or process-group call is refused sees the fixed message `namespace is not allowed for this caller` ([polyglot](polyglot.md)). Rejected alternatives: letting the deployer name any namespace of its tenant (a restricted admin token would widen itself through its application), and a wildcard for operator specs (one forgotten `*` would hand the whole tenant to code).

Rejected alternatives: a positional `allowed_namespaces` argument next to `allowed_service_links` (a swapped pair of collections compiles), a per-registry global rule (it cannot tell guest code from the node's own sends), and a proto error code (the denial is a Rust variant like `VisibilityDenied`). Deploying code is not a way for a restricted token to widen its reach: `DeployApplication` and `DeployModule` are `TenantAdmin` methods, and the deployer may only name extras it can itself reach.

Guest host calls and the in-process trait. Every denial has the one text `NAMESPACE_NOT_ALLOWED_MESSAGE` (defined once in `plexspaces-common`; the context, registry and `ActorRef` errors print it), so an existing and a missing target answer alike. Stopping an actor stays in the own namespace (a declared extra covers sends only) and gets the same text. A failed hop to another node answers a restricted caller with one fixed text (see "Remote hop errors" under [Link, monitor, unlink, demonitor](#link-monitor-unlink-demonitor)). Shard-group calls authorize the `sender_id` and `reply_to` of their messages inside the `*_internal` functions the gRPC handlers share, so the in-process trait is checked too; the guest host also sets the sender to the calling actor and clears a guest-chosen `reply_to` and `correlation_id` (the reply route is the framework's). A guest registering an object whose id parses as a canonical actor id is checked against its grant like the gRPC service does. A guest `demonitor` names only the monitor its own actor set (the sender keeps one reference table keyed by the calling actor and the registry removes a monitor only for the watcher that set it). Rejected: a per-registry rule for monitors (the watcher is the owner).

**Per-call limits.** A guest or API caller chooses these sizes and every unit is a spawned actor or a table entry, so each is bounded; a larger job is several calls. Rejected for each: no bound (one call grows until the node fails).

| Limit | Value | Meaning |
|-------|-------|---------|
| `MAX_SHARD_COUNT` | 10,000 | Shards of one `CreateShardGroup` call |
| `MAX_PLACEMENT_NODE_IDS` | 10,000 | Explicit placement nodes of one call (matches `MAX_SHARD_COUNT`: a shard per node); each entry costs a node lookup per shard round |
| `MAX_SPAWN_REQUESTS` x `MAX_SPAWN_INSTANCES` | 100 x 1,000 | Requests per `SpawnActors` call and instances per request (`instances_count` 0 means 1). The instances spawn one after the other, so one call spawns at most 100,000 actors; checked once in the in-process `spawn_actors` that the gRPC handler calls |
| `MAX_SHARD_TIMEOUT_SECS` | 3,600 | A shard-group call timeout above one hour is clamped to it, a negative one to zero (`clamp_proto_timeout`) |
| `MAX_BARRIERS_PER_GROUP` | 1,000 | Distinct barrier ids a shard group records (a new id beyond it is `RESOURCE_EXHAUSTED`) |
| `MAX_BARRIER_ID_BYTES` | 256 | Length of a `barrier_id` in bytes (longer is `INVALID_ARGUMENT`, checked before the group is read) |
| `MAX_MONITORED_TARGETS_PER_WATCHER`, `MAX_WATCHERS_PER_TARGET` | 1,000 each | Monitor table bounds (see "Link, monitor, unlink, demonitor") |
| `MAX_LINKS_PER_ACTOR` | 1,000 | Links of one actor (the 1,001st is `RESOURCE_EXHAUSTED`) |
| `node.actor_quota` | default 100,000 per tenant | Actors one tenant may have registered on a node, passivated virtual actors included (see "Actor quota") |

#### Actor quota

One tenant must not fill a node with actors. `node.actor_quota` (`default_max_actors` plus `tenant_overrides` per tenant id; every cap must be positive, there is no "unlimited", and an absent quota selects the finite default of 100,000) caps the actors a tenant has registered on this node, passivated virtual actors included. The registry admits every new inventory entry against the cap under its inventory lock, in the one place all registration paths share (direct spawn, typed spawn helpers, the builder, WASM application actors, supervisor children and restarts, virtual actor indexes), so no path can skip the check and concurrent registrations cannot overshoot; the count moves under the same locks as the inventory (an actor's removal takes the actors lock and then the inventory lock, like a registration), so it cannot drift from it. An entry already in the inventory (a restart, the activation of a passivated virtual actor, a re-registration) takes no new slot. A virtual actor keeps its entry, and so its slot, when its instance stops or passivates, because its metadata stays and it remains addressable; the entry leaves with the metadata when the application's namespace is undeployed. Rejected: dropping the entry at passivation (a tenant could grow the virtual actor manager's metadata past the cap, and a wake-up would need a new slot). An actor refused after it started is stopped by `register_started` itself, so no caller can leave it running. A supervisor restart refused this way (another actor of the tenant took the old instance's slot first) is an ordinary failed replacement: the supervisor publishes `CHILD_RESTART_FAILED` with the fixed cap text as reason and retries the replacement after the child's backoff within the restart budget; the child is removed only when the budget is spent (`MaxRestartsExceeded`). The event comes from the one place every failed replacement passes (not from the quota), so a start or init error is reported the same way, with the fixed reason "the replacement could not be started" (the runtime's own error stays in the error log, never in an event a parent receives); a nested supervisor that cannot start again is reported the same way and the failure escalates like a failed worker restart; `FilterCritical` propagation forwards it to the parent because the child is left without an instance. Rejected: reusing `CHILD_FAILED` (consumers counting crashes would count a failed restart twice). `spawn_from_spec` and `CreateShardGroup` first check, without holding anything, that the new actors fit, so a tenant at its cap fails before a behavior is created or a shard starts; that check is only a fast failure, the admission is the enforcement. A refusal is `RESOURCE_EXHAUSTED` with the fixed text "the actor limit of the tenant is reached" (no counts, nothing about other tenants) and is counted in `plexspaces_actor_quota_refusals_total{tenant_id}`. A deployment whose actors the cap refuses keeps that contract: the refusal travels typed (`SupervisorError::ActorLimitReached`, `ApplicationError::ActorLimitReached`) to the one start-error mapping, which answers gRPC `RESOURCE_EXHAUSTED` and the HTTP deploy route 429 with the same fixed text, and the application is recorded as `Failed`; a native (spec) application's children are spawned through the actor factory, whose refusal is mapped to the same `ApplicationError::ActorLimitReached`. Rejected: the generic 500 "internal error" every other start failure gets (a caller could not tell a limit from a server fault or react to it). The cap is per node; a group placed on several nodes is checked by each node for its own shards. Rejected: a reservation taken by each spawn path (a new path can forget it); counting the inventory when a spawn is checked (not atomic with the insert, O(actors)); a cap of 0 meaning unlimited (a typo would switch the protection off); a per-tenant store with an admin API (a separate project).

List paging follows the rule in [Paging inputs](#paging-inputs): a negative limit or offset is `INVALID_ARGUMENT`, 0 is the default page of 100, and a limit above 1,000 is capped. `FROM_REGISTRY` placement lists the nodes of this node's own cluster only: a `placement.cluster` that names another cluster is refused, because the node registry spans clusters and a guest chooses the placement. A cluster the registry lists with more than `MAX_PLACEMENT_NODE_IDS` nodes is refused, not truncated: placing on a prefix would be an arbitrary choice, so the caller names the nodes in `placement.node_ids`. `NODE_IDS` placement may name only this node or nodes the registry lists for the same cluster; any other id is refused with one fixed text that names no node, so the answer does not say which ids exist. A remote hop of `CreateShardGroup` that fails gives a restricted caller the fixed remote-hop text (see "Remote hop errors" under [Link, monitor, unlink, demonitor](#link-monitor-unlink-demonitor)).

SWIM peer identity. A probe reply never sets identity: the peer-reported node id is accepted only when it equals the probed id or the target is an `_unknown_*` placeholder, and then only if it is neither a thin id, the local id, nor an id this node already knows at another address; otherwise the probed identity (id and address) is kept and `plexspaces_swim_peer_identity_rejected_total` counts it. The address is always the probed one, never one from the reply. Thin nodes join only by registration (`/ws`): gossip about a thin id (alive, suspect) is ignored before any member lookup and counted by `plexspaces_swim_gossiped_thin_refused_total`, so an existing local thin member is never rewritten or removed by a peer. Rejected: trusting the reported id (a peer could take over another member's row). No gossip ingestion exists today: `refuse_gossiped_thin` and the address rewrite on a higher incarnation are the contract for a future one. `resolved_identity` is first-claim-wins, so a restarted node that comes back with a new address and the same id is refused while the old member is still known (an availability trade-off for not letting a peer take over a row). SWIM has no anti-entropy or `SyncMembership` RPC, and `PingReq` answers gRPC `Unimplemented` ([Services](services.md)).

The tier-1 and service checks above still apply to every call that arrives over gRPC or HTTP.

The request flow, from the wire to the database query:

```text
                   gRPC Request
    │                               │
    ▼                               ▼
JWT Middleware              gRPC auth layer (JWT / node token)
    │                               │
    ├── Extract tenant_id ──────────┤
    │   (from JWT claims)           │
    │                               │
    ▼                               ▼
┌────────────────────────────────────────────────────┐
│               RequestContext                        │
│  - tenant_id: from auth (verified JWT)             │
│  - namespace: from application/actor or param      │
│  - user_id: from JWT claims                        │
│  - request_id: generated (ULID)                    │
└────────────────────────────────────────────────────┘
    │
    ▼
Service Layer → Repository Layer → Database Query
    │                                   │
    └───────────────────────────────────┘
      All queries filter by tenant_id + namespace
```

### Namespace in ActorRef

The `ActorRef` stores the actor's namespace:

```rust
pub struct ActorRef {
    id: ActorId,
    namespace: String,  // Source of truth for namespace
    inner: ActorRefInner,
    // ...
}

// The caller's RequestContext (tenant from auth) is passed to every send; the ActorRef
// refuses a caller from another tenant.
actor_ref.tell(&ctx, message).await?;
```

### Services That Take Namespace Explicitly

For services not tied to a specific actor (locks, registry, keyvalue), namespace is passed as a parameter:

```rust
// Lock service - namespace as parameter
lock_manager.acquire_lock(&ctx, options).await?;

// KeyValue service - namespace as parameter  
kv_store.get(&ctx, namespace, key).await?;

// Registry service - namespace as parameter
registry.register(&ctx, namespace, key, value).await?;
```

Tenant filtering is **always** applied to these services based on `ctx.tenant_id()`.

#### Page tokens

Every keyset list pages with `page_token` / `next_page_token`. The codec, scope check and size
policy live once in `plexspaces_common::paging`; each storage defines only its own typed key.
Users today: the object registry `Discover` call (the WASM `registry` host function shares it)
and the five workflow storage lists (`list_definition_versions`, `list_definitions`,
`get_step_execution_history`, `list_executions_by_status`, `list_stale_executions`) with the
workflow service's `ListDefinitions` / `ListExecutions` / `GetStepExecutions` and the dashboard's
`GetWorkflows`. A token is an unsigned position marker,
`v1.` and the hex of the last key read; it is neither signed nor secret, and a client can write
one for any key. Decision: unsigned, because signing needs a key distributed to every node and
would not change what a caller can see. It is safe because it never selects what a caller may
see: every query is filtered by the caller's own tenant and namespace, every key carries its
tenant and namespace, and a token that names another tenant (outside the system scope) or
another namespace is rejected with `INVALID_ARGUMENT`. A forged token can only move the caller's
own sweep to a different position. Do not rely on the encoding to hide key contents. Tokens
longer than the storage's bound, with an unknown version or malformed are rejected the same way.
Object registry `Discover` always orders by registry key, so
`sort_by` and `descending` are rejected with `INVALID_ARGUMENT` instead of being ignored.
Tenant, namespace and object id are limited to 255 bytes at registration, which bounds a token
at 1561 characters (`MAX_TOKEN_LEN`).

Workflow storage tokens carry `[tenant, namespace, sort values, id]` (the DynamoDB stale scan
token holds one such cursor per shard query); every field is escaped (`%`, NUL), so the bound is
9193 characters (`MAX_PAGE_TOKEN_LEN`, the `max_len` of the proto fields; the stale scan, not
exposed to clients, has the larger `MAX_STALE_TOKEN_LEN`). The bound counts bytes: tenant,
namespace, definition id and version are limited to 255 bytes. A token of another tenant or
namespace is rejected with the storage's `InvalidDefinition` ("invalid page token: belongs to
another tenant" / "... namespace"), which the services answer as `INVALID_ARGUMENT`, the same as
a malformed or too long token, and a token whose key parts do not fit the query (a DynamoDB
shard that is not a wanted shard, a step id of another execution, a version token for another
definition, a position that is no number or no PostgreSQL timestamp). The cross-tenant recovery
scan (`list_stale_executions` without `only_scope`) accepts a token of any tenant, as it reads
every tenant; with `only_scope` every cursor must belong to that scope. A token is bound to its
SCOPE only, not to the list that issued it: it is validated per query, and one that fits the
query only moves the sweep, like a forged one. A control character (NUL included) in ANY field
of a workflow storage token, and a byte below `#` (space, `!`, `"`) or an empty value in an id or
version field, is a malformed token, refused before a backend sees it because
PostgreSQL rejects a NUL in a text parameter; the object-registry tokens keep their wire
behaviour (`ObjectKey::to_bytes` NUL handling). Forged tokens (hostile `%` and
quote characters, other tenants' names, control characters) are conformance scenarios of every
storage backend.

## Node-to-Node Authentication

### What is and is not enforced

- **Enforced**: with authentication enabled, every gRPC call between nodes carries a **node token** (see "gRPC authentication and the node-to-node trust model"). Peers verify it with the cluster JWT key and constrain what it may do.
- **Inbound TLS and mTLS (opt-in).** `runtime.security.mtls.inbound_tls` selects what the node's listeners (the HTTP/gRPC port and the blob REST port) do: `off` (default) serves plain TCP, and TLS is the job of a proxy in front; `tls` terminates TLS with the server certificate and key; `mtls` also requires every client to present a certificate that chains to `ca_certificate_path`. The paths are the ones the outbound connections use (config first, then `PLEXSPACES_MTLS_{SERVER_CERT,SERVER_KEY,CA_CERT}`), so a node has one identity; a missing path, an unreadable file or invalid PEM fails startup naming the key. The handshake and the request head share one 10 s budget in the accept loop (what the handshake leaves is what the head has), at most 256 handshakes run at once per listener (a flood of handshakes cannot starve the connections already served; it is no substitute for a per-address limit at the network edge), the certificate, key, CA and revocation lists are re-read every `inbound_tls_reload_interval_seconds` (default 60) and a changed set is swapped in for new connections without a restart (a set that fails to load or build is refused, logged once, counted in `plexspaces_inbound_tls_reload_total{result}` and the old one keeps serving; contents are compared, not modification times, so Kubernetes secret-mount symlink swaps work), under `mtls` the PEM lists in `inbound_tls_crl_paths` are enforced (a listed certificate is refused, a certificate whose issuer has no list among them is refused, only the client certificate is checked, not the chain above it, so one list from the issuing CA is enough; a file with no PEM list or a list past its `nextUpdate` refuses the whole set when loaded, at startup or on reload, and a list that expires while the files stay the same is logged once and counted as `crl_expired`; CRL paths with mode `tls` are a startup error; no OCSP or fetching, which would add network calls to the handshake), a key file readable by group or others is warned about, ALPN offers `h2` and `http/1.1`, and WebSocket, gRPC and the connection limits are unchanged. A client certificate only gates the connection: it is never a source of identity or tenant (JWT and node tokens still authenticate calls). Rejected: a separate `runtime.grpc.tls` block (a second copy of the paths) and turning inbound TLS on with `enable_mtls` (every node with outbound mTLS and a plain listener would break). `mtls.enable_mtls: true` still also runs the startup file check and `auto_generate_certs` still writes a development CA and certificate into `cert_dir`.
- **mTLS path precedence**: the release config first, then the environment, the same rule as the JWT key (`plexspaces_common::config_then_env`, used by config conversion, the startup check and `config_manager::initialize`). A non-blank `ca_certificate` / `client_certificate` / `client_private_key` / `cert_dir` under `runtime.security.mtls` wins; the `PLEXSPACES_MTLS_*` variables only fill blanks, so a stale variable cannot replace what a reviewed file names. Rejected alternative: environment first (a leftover variable would override the file). The startup check and the code that dials peers (`build_connection_manager` in `crates/services/src/service_initialization.rs`) resolve the paths through one function (`plexspaces_common::security_validator::MtlsFilePaths::resolve`), and both return the trimmed value.
- **Outbound TLS**: only when `runtime.security.mtls.enable_mtls` is explicitly `true` (design decision: certificate defaults such as auto-generated certificates, or leftover `PLEXSPACES_MTLS_*` variables, never switch a node's transport; rejected alternative: enabling TLS whenever three existing files are found).
  - The CA certificate, certificate and key paths then come from the config, else from `PLEXSPACES_MTLS_CA_CERT`, `PLEXSPACES_MTLS_SERVER_CERT` and `PLEXSPACES_MTLS_SERVER_KEY`; if one of them is missing the node logs a warning and stays on plaintext.
  - With TLS on, the connection manager dials peers over TLS with that client certificate and verifies the peer against the CA (server name `plexspaces.local`).
  - The scheme follows the transport, not the stored address: peers are advertised and stored as `http://host:port`, and a connection manager with TLS configured always dials `https://host:port` (`plexspaces_common::dial_endpoint`), so it never downgrades to plaintext.
  - Their TLS must be terminated by something
  - Whether a channel is TLS is read back from the scheme of the endpoint tonic dials, and that same value decides whether the node token may be attached; the startup log field `mtls_outbound` reports whether the connection manager actually has TLS (a missing certificate file or a load failure leaves it plaintext), not just whether the environment variable is set.
  - Peer identity comparisons (`trust_peer`, address equivalence) use `canonical_node_address_key`, which ignores the scheme.
  - Inbound TLS is separate and opt-in (`inbound_tls`, above); the tests of the outbound transport are listed in [testing.md](testing.md#outbound-tls-tests), those of the inbound listener are `http_serve` (handshake, mutual TLS, stalled handshake) and the node `inbound_tls` tests.
- **Startup rule**: with authentication enabled the node refuses to start unless that outbound TLS is configured or `allow_insecure_node_transport: true` is set in the security config. With the opt-in, the node token is sent over plaintext **only** to the peers listed in `cluster_seed_nodes`; any other plaintext destination gets no token and the call fails (`UNAUTHENTICATED`, counted in `plexspaces_node_token_withheld_total`). The opt-in logs a warning at startup. Use it for development and isolated test clusters only.
- **Single node is exempt**: a node with no `cluster_seed_nodes` configured does not need TLS or the opt-in to start with authentication enabled. It dials no configured peer, so it has no node token to send. The node token source is still installed and the interceptor stays fail-closed: a call to any peer that is neither reachable over TLS nor a trusted seed (for example a node that later joins and is dialled back, or an application's `seed_nodes` connected at deploy time) is refused with `UNAUTHENTICATED` and counted in `plexspaces_node_token_withheld_total`, never sent without credentials. Give a node seed nodes only together with TLS or the explicit plaintext opt-in.
- **Authentication disabled on a public bind is refused.** With `disable_auth` every caller is served as an administrator of every tenant, so a node whose `listen_addr` is not a loopback IP (`0.0.0.0`, `[::]`, a LAN or public address) refuses to start unless `allow_unauthenticated_public_bind: true` is set in the security config (or `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`). With the opt-in the node starts and logs a prominent warning (`AUTHENTICATION IS DISABLED ...`). A loopback bind (`127.0.0.1`, `[::1]`) never needs it, and neither does a node with authentication enabled. Use the opt-in for isolated development networks and throwaway containers only. The bundled `release.yaml` (auth off, `0.0.0.0`) sets it with a comment; `release-auth.yaml` does not.

### Certificate management

Production certificates should come from your PKI (cert-manager, Vault, a mesh CA). Example CA and server certificate generation with `openssl`:

```bash
openssl genrsa -out ca.key 4096
openssl req -new -x509 -days 365 -key ca.key -out ca.crt
openssl genrsa -out server.key 4096
openssl req -new -key server.key -out server.csr
openssl x509 -req -days 365 -in server.csr -CA ca.crt -CAkey ca.key -out server.crt
export PLEXSPACES_MTLS_CA_CERT=/certs/ca.crt
export PLEXSPACES_MTLS_SERVER_CERT=/certs/server.crt
export PLEXSPACES_MTLS_SERVER_KEY=/certs/server.key
# and, in the release config: runtime.security.mtls.enable_mtls: true
```

Certificate rotation is not automated: replace the files and restart the node.

## User API Authentication (JWT)

### Overview

JWT authentication provides secure access to user-facing APIs:

- **HTTP API**: JWT validated at the HTTP gateway; `tenant_id` comes **only** from validated JWT claims (never from client-sent headers like `x-tenant-id`).
- **gRPC**: One authentication layer (`node::grpc_auth`) wraps every gRPC and gRPC-Web service. It validates the Bearer JWT with the same code as HTTP, strips client-supplied identity headers and stamps them from the claims. See "gRPC authentication and the node-to-node trust model" below.

The JWT middleware:

- Validates JWT signature and expiration
- Supports **ES256** (ECDSA P-256, asymmetric) only; HS256 shared secrets are rejected
- Extracts `tenant_id`, `roles`, `groups`, and `is_admin` from claims
- Sets request metadata from claims only (prevents header injection)
- Propagates tenant context via RequestContext
- Exposes a **JWKS endpoint** (`GET /.well-known/jwks.json`) for ES256 public key discovery

### JWT Claims (HTTP and gRPC)

Standard and custom claims used by PlexSpaces:

| Claim      | Type    | Required | Description |
|-----------|---------|----------|-------------|
| `sub`     | string  | Yes      | Subject (user ID) |
| `exp`     | number  | Yes      | Expiration time (Unix seconds) |
| `iat`     | number  | Yes      | Issued at (Unix seconds) |
| `tenant_id` | string | Yes    | Tenant identifier (required for multi-tenant isolation) |
| `roles`   | array   | No       | Role names for RBAC |
| `groups`  | array   | No       | Group names |
| `is_admin`| boolean | No      | Admin privilege flag |
| `namespaces` | array | No      | Namespaces of the token's tenant it may reach: namespace names or `"*"` (every namespace of the tenant). Absent or empty means **none** (fail closed) |

**Namespaces claim**: a JSON array of strings, like `roles` and `groups`. Each entry is `"*"` or a valid namespace name (`[A-Za-z0-9._-]`, at most 128 bytes, not only dots); empty entries are rejected and a list holds at most 64 entries. One validator (`plexspaces_common::validate_namespace_entries`) is used at every issuance path: `jwt-create`, HTTP and gRPC API-token creation (`CreateApiToken`), the user grants (`GetOrCreateByEmail`, `SetUserGrants`) and the OIDC config. A tenant admin (`is_admin`) implicitly reaches every namespace of its **own** tenant; a restricted token never reaches the empty "no namespace" scope. The claim helper `JwtClaims::allows_namespace(request_tenant, ns)` holds these rules in one place, including the tenant check: a token of another tenant reaches nothing there, an admin included; the only cross-tenant holder is the system scope (an admin with an empty `tenant_id`). The auth layers and the request context enforce the claim (see [Namespace authorization](#namespace-authorization)).

**Who may grant what (minter cap)**: a token minted through the API is capped at its minter. Every requested entry must be allowed by the minter's own namespaces, so `"*"` needs a minter that holds `"*"` or is a tenant admin; an over-grant is refused (HTTP `403`, gRPC `PermissionDenied`), never silently narrowed. A token minted **for another user** is additionally capped by that user's `allowed_namespaces` (the intersection; a `"*"` on one side defers to the other). Requesting no namespaces yields a token that reaches none. Over gRPC the minter's grant is the `allowed_namespaces` of the request context, i.e. the trusted `x-allowed-namespaces` header stamped from the caller's verified token, so a non-admin member can mint only what its own token holds. API-token claims omit an empty `aud` array.

**Security**: When auth is enabled, `tenant_id` comes from the verified JWT only. Client-provided `x-tenant-id` is **not** trusted; the gateway and the gRPC auth layer overwrite it from the validated token. Tenant names are restricted to `[A-Za-z0-9._-]`, at most 128 bytes, and `plexspaces-node`, `__other__`, `system`, `plexspaces` and (with auth on) `default` are reserved; names match ignoring ASCII case (`SYSTEM` and `Default` are refused like `system` and `default`). `plexspaces` (`INTERNAL_PUBLICATION_TENANT`) is the tenant under which the node publishes its configured service links to the object registry at startup; the node builds that context itself, so reserving the name does not affect the publication.

#### Rejected alternatives behind the code comments

- **Namespace authorization guard (`node/src/namespace_gate.rs`).** Rejected: a runtime registry (every handler would have to register itself, the discipline the table checks), substring search of the sources (it accepts a comment, a string, a dropped result and a missing function), a dataflow analysis (large, and it would still need the service tests), and a bare authorize call per handler instead of a chokepoint (a missed handler stays open and the call is duplicated). The `policy_gate` module uses the same `syn` technique for the HTTP routes.
- **HTTP policy gate (`node/src/http_routes/policy_gate.rs`).** Handlers keep no idea of their own about who may call (no `is_admin` test, no inline refusal): every route path is a constant of the gate module and the tests keep a row per route with its gRPC methods. Rejected: a gate in each route module (they drift) and discovering the routes by scanning the router (axum does not list its routes). A `SystemOnly` row has no user caller, so the HTTP route refuses every JWT user, a tenant admin included; rejected: letting a tenant admin through (the HTTP port would give a platform-operator capability the gRPC port withholds). The gate answers 403 with the policy row's message and `GET /api/v1/nodes` maps it to its own text in the handler; rejected: a message field on `GatedRoute` (`authorize_caller` would have to take the route, not the method).
- **Reserved tenant names.** Rejected: a separate registry key space for internal rows (every reader would need to know about it) and a migration that renames an offending stored tenant (the operator decides what a tenant that held a reserved name becomes). The reserved names are rejected at every door where a tenant is claimed or stored from outside; the node's own context for the internal publication is built in process and never passes through those doors.
- **The empty namespace.** `namespace_grant_covers` covers it only for a wildcard or an admin, so a token restricted to named namespaces cannot reach tenant-wide scope by naming nothing. Rejected: treating the empty namespace as "any namespace of the grant" (a request naming none would act in whichever namespace a service defaults to, which a restricted token was never granted).
- **Download headers and service-link URLs.** The download name is reduced to its last path segment, cut to 200 characters (`MAX_FILE_NAME_CHARS`) so the header stays bounded (each non-ASCII character grows to up to 12 encoded bytes), and sent twice: an ASCII `filename` fallback and a percent-encoded UTF-8 `filename*`. Rejected: interpolating the name into a quoted string (a quote or CR/LF breaks the header) and each surface carrying its own escaping. A service link is STORED in its canonical form at every entry (configuration load and `AddServiceLink`), so every reader, the client that dials and a later comparison see the string that was judged. Rejected: storing the text as given and re-validating on each read.
- **Stored reserved tenant rows.** The node refuses to start (no renaming migration): what the tenant, its users, tokens and data should become is the operator's decision, a silent rename would orphan data keyed by the old name. Rejected: starting with the row (the reserved name stays claimable through its tokens) and dropping it (data loss).

#### Reserved tenant names

One function, `plexspaces_common::validate_tenant_name(name, auth_enabled)`, decides what a tenant name may be, and every door that can run with authentication off passes the node's actual authentication mode (tenant creation through `SqlTenantRepository::new(pool, auth_enabled)`, the apps-directory loader, release specs, the HTTP deploy); the doors that read tokens (the gRPC auth layer, the HTTP surfaces) and `plexspaces jwt-create` apply `true`, because a node with authentication off reads no tokens. `default` (the no-auth tenant) is reserved only with authentication on and is a usable tenant on a node with authentication off; the other reserved names are refused in both modes, and all of them match ignoring ASCII case. A reserved name is refused at every door where a tenant is claimed or stored from outside: the claims of the gRPC auth layer and of the HTTP surfaces (the HTTP auth middleware, the WebSocket upgrade and the blob REST server, through `http_gateway::claims_with_claimable_tenant`; `401`), tenant creation, the apps-directory loader (a directory with such a name is skipped), tenant names in release specs (the entry is skipped and logged), `plexspaces jwt-create` (it refuses to mint such a token), and a startup check: the node REFUSES TO START when a stored tenant row already carries a reserved or invalid name (`refuse_reserved_tenant_rows`; the message names the row's slug and id). The node's own internal context for the publication never passes through those doors. Decision: refuse to start and let the operator rename or delete the row. Rejected alternatives: a migration that renames the tenant (what the tenant, its users, tokens and data should become is the operator's decision, and a silent rename would orphan data keyed by the old name), starting with the row (the reserved name would stay claimable through its tokens) and deleting it (data loss).

The startup check needs a readable user schema. With `auto_migrate` off the schema is the operator's; when the `tenants` table cannot be read, a node with authentication ON refuses to start (tokens and tenants cannot be checked), and a node with authentication OFF skips the user service with a warning and starts (`user_schema_usable` in `crates/node/src/node/grpc_server.rs`). A row with a reserved or invalid name stops the node in both modes. The same rule covers a user database that cannot be opened. The error text of a connection string that is not a SQLite URL never contains the string, which may hold credentials.

#### Dashboard pages

The dashboard HTML pages are public (`/dashboard/node/{node_id}`, `/dashboard/metrics/{node_id}`, `/dashboard/application/{name}`, `/dashboard/tenant/{tenant_id}`) and put the path segment into the page. The segment is escaped where it is substituted, by the place the placeholder sits in: element text gets an HTML escape (`&`, `<`, `>`, `"`, `'`), a single-quoted script string (`const nodeId = ':node_id';`) gets a JS escape in which every character but ASCII letters, digits, `-`, `_` and `.` is a `\u{..}` escape (`fill_template` in `crates/dashboard/src/dashboard_handlers/pages.rs`). Rejected alternative: refusing ids with punctuation, which would hide the pages of legitimate ids. The tests substitute a script payload into each page.

### Creating JWT Tokens (CLI)

Use the PlexSpaces CLI to create tokens for local or integration testing:

```bash
# Create a JWT signed with the node's ES256 private key
# (key file from --private-key-file or PLEXSPACES_JWT_PRIVATE_KEY_FILE)
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
cargo run -p plexspaces-cli -- jwt-create \
  --tenant-id internal \
  --sub system \
  --roles admin \
  --groups "ops,dev" \
  --is-admin \
  --exp-hours 1

# Or pass the key file explicitly
cargo run -p plexspaces-cli -- jwt-create \
  --tenant-id my-tenant \
  --sub user@example.com \
  --roles "read,write" \
  --namespaces "staging,prod" \
  --private-key-file ./certs/jwt-es256.pem \
  --exp-hours 24
```

`--namespaces` takes a comma-separated list of namespace names, or `"*"` for every namespace of the tenant. Without it the token carries no namespaces and reaches none (the CLI prints a hint on stderr). The CLI signs with the node's key, so no minter cap applies to it.

The CLI prints the token and a usage hint. Use it in HTTP requests as `Authorization: Bearer <token>`.

### Configuration

Configure JWT in your `release.yaml` (or `release-auth.yaml`):

```yaml
runtime:
  security:
    jwt:
      enable_jwt: true
      private_key_pem: ""             # Inline PEM → reads PLEXSPACES_JWT_PRIVATE_KEY env var
      private_key_file: ""            # Path to PEM → reads PLEXSPACES_JWT_PRIVATE_KEY_FILE env var
      auto_generate_key: false        # Only honoured when auth is disabled; with auth on a persistent key is required
      issuer: "plexspaces"            # Not enforced: the validator does not check iss
      jwks_url: ""                    # Not enforced: external JWKS validation is not implemented
      allowed_audiences:              # Not enforced: the validator does not check aud
        - "plexspaces-api"
```

Only `enable_jwt`, `private_key_pem`, `private_key_file`, and `auto_generate_key` are read at runtime. (`JwtConfig` has no HS256 secret, algorithm, token TTL or claim-name fields and `SecurityConfig` has no `api_keys`; the protobuf field numbers are contiguous with no `reserved` entries, so a serialized config must be written with the current numbering.) `issuer`, `jwks_url` and `allowed_audiences` are accepted but not enforced (`iss` and `aud` are not checked, and JWKS validation is not implemented). **Design decision:** the signature already proves the cluster's own key issued a token and access is scoped by `tenant_id`, not by an audience, so the two checks are reserved for accepting tokens from an external identity provider (which needs JWKS validation); enforcing them now would reject the node's own tokens for no security gain (comment on `validate_es256_token` in `crates/grpc-middleware/src/jwt.rs`). The claim names are fixed (`tenant_id`, `sub`), token lifetimes are chosen by whoever issues the token (there are no `token_ttl`, `refresh_token_ttl`, `tenant_id_claim` or `user_id_claim` options in the proto or the YAML, because nothing would read them), and the algorithm is always ES256. `auto_generate_key` defaults to `false` and is honoured only when authentication is disabled; with authentication on it is ignored and a missing key stops startup. Tokens are validated only against the node's own ES256 key.

**Unknown keys are rejected everywhere.** Every section of a release YAML (not just `jwt`) fails the config load with an "unknown field" error naming the offending key (for example `locks_backend`). A leftover `secret`, `algorithm`, `tenant_id_claim`, `user_id_claim`, `token_ttl`, `refresh_token_ttl` or `disable_auth_for_testing` key therefore fails startup instead of looking honoured. The same holds for `security.api_keys`, `security.authz_config` (`policy_file_path`) and `service_identity.public_key`: they would be parsed and dropped, because authorization is the built-in policy table and API tokens are signed JWTs, so they are rejected rather than kept as a silent no-op (the YAML structs do not carry them; the `service_identity` block itself is still accepted and its private key is masked in logs, but it is **not read at runtime**: it is a deliberate placeholder kept for a per-node credentials design (per-node asymmetric keys with a replay cache, then tenant/method-bound tokens), an exception to this rule. Node-to-node calls authenticate with the cluster JWT key and outbound mTLS uses `mtls`; do not rely on `service_identity` for anything). The proto has no `SecurityConfig.api_keys` field and no API-key message. The reason: a security option that is silently ignored is worse than a startup error, because the operator believes it is active. See [Installation](installation.md#release-yaml-validation).

### Key Management

**ES256 (Asymmetric, Preferred):**

PlexSpaces uses ECDSA P-256 (ES256) by default. The private key signs tokens; the corresponding public key verifies them and is exposed via the JWKS endpoint.

**Key resolution** (one shared rule used by config loading, startup validation, the auth snapshot and `JwtKeyPair::from_config`, so they cannot disagree):
1. If either `private_key_pem` or `private_key_file` is set in the release config, the environment is **not consulted at all**.
2. Otherwise `PLEXSPACES_JWT_PRIVATE_KEY` (inline PEM) and `PLEXSPACES_JWT_PRIVATE_KEY_FILE` (path) are read.
3. Blank (whitespace-only) values count as unset and the file path is trimmed, so a stray space never names a file.
4. If both a PEM and a file remain, the PEM wins and one warning is logged, by the loader that builds the key (the resolver itself is silent because config conversion, validation and loading all call it during one startup).
5. A configured key *file* that does not exist is generated and saved there with mode `0600` only by a node **without seed nodes** (also with authentication on). With authentication on and `cluster_seed_nodes` set, a missing key file stops startup with an error naming the path: each node would otherwise generate a different key and reject its peers' tokens. The rule is about the node's own seed list, not about whether a cluster exists: the first node of a cluster (empty `cluster_seed_nodes`) may generate the key file, and any node with seed nodes, even a list that names only itself, refuses to. Create the key once and distribute it (Kubernetes Secret, shared volume). An ephemeral in-memory key is never used when authentication is enabled.
6. A key file with a mode that lets the group write it or others touch it (`mode & 0o027`) logs a warning; `0600` and `0440` (a Secret mounted with `defaultMode: 0440` and `fsGroup`) do not.

Why config first, then environment, and not a per-field merge: a stale `PLEXSPACES_JWT_PRIVATE_KEY` left in a shell or container image must not silently replace the key file an operator configured, nor pair a config PEM with an environment file path. Why the PEM wins over the file instead of failing the start: `from_config` has always documented the PEM first, and one source is enough to proceed; the warning makes the conflict visible.

**First start on a shared path.** Generating the file is race-free: each starter writes a private temp file (named with its pid and a ULID, mode `0600`) and hard-links it to the target, which fails if the file already exists; the starter then reads the published file back. Nodes that start at the same moment on a shared volume therefore all end with the same key, whichever node won. A `rename` would instead let each node overwrite the previous winner's key. The target directory must support hard links (ordinary Linux and macOS filesystems do; some network and FUSE mounts do not: provide the file instead of generating it there). For a cluster, prefer distributing one key (a Kubernetes Secret) over generating it on a shared volume.

**Startup.** With authentication enabled the node resolves the key **once** at startup and shares it between session/API-token signing and HTTP/gRPC verification and node tokens. If no persistent key is configured, or `PLEXSPACES_JWT_SECRET` is set, the node **refuses to start** with an explicit error. The key is required even when `jwt.enable_jwt` is `false`: `enable_jwt` only controls the early check in `validate_security_config` (see below), while node-to-node tokens are signed with the same key. Use the same key (file or PEM) on every node of a cluster. Rotating the key invalidates every user and node token; roll all nodes to the new key together.

**Generate a key manually:**
```bash
openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem
```

`plexspaces jwt-create` signs with an **existing** key only: if the file named by `--private-key-file` (or `PLEXSPACES_JWT_PRIVATE_KEY_FILE`) does not exist, the command fails instead of generating one. A mistyped path would otherwise yield tokens signed with a key no node trusts.

**Key formats.** The key file or inline PEM may hold a SEC1 (`BEGIN EC PRIVATE KEY`, what the `openssl ecparam` command above writes) or PKCS#8 (`BEGIN PRIVATE KEY`) ES256 key. Parsing and re-encoding use the RustCrypto `p256` crate (`jwt_keys.rs`); `jsonwebtoken` still signs and verifies. If the text holds several PEM blocks (a certificate chain, a second key), the **first** `PRIVATE KEY` / `EC PRIVATE KEY` block is used and the others are ignored. Text with no such block (only a public key or certificate, an RSA or encrypted key) is the typed error `JwtKeyError::NoPrivateKey`, and a block that is a private key of another algorithm or curve (Ed25519, P-384, RSA PKCS#8) is `InvalidKey`; a key file that exists but is unusable is never overwritten. Rejected alternative: concatenating every block's base64 body, which is what the earlier hand-written decoder did and which corrupted such a file.

**Key ID.** `kid` is the RFC 7638 JWK thumbprint of the public key (base64url SHA-256 of `{"crv":"P-256","kty":"EC","x":...,"y":...}`, 43 characters), identical on every node that holds the key and for any other implementation of the RFC. It replaces a 32-bit prefix of a hash, which could collide across rotated keys. Tokens issued before the change carry the old `kid` in their header; the verifier does not look the `kid` up (it verifies against the node's one key), so they stay valid.

**JWKS Endpoint:** `GET /.well-known/jwks.json` returns the ES256 public key in JWK format. External services can use this to verify PlexSpaces-issued tokens without sharing secrets. The JWK is built from the parsed key when the key pair is constructed, so the endpoint cannot return an empty set because of a late parse failure (the earlier `jwks_json` swallowed such errors).

**HS256 is not supported.** There is no `secret` configuration key, and `PLEXSPACES_JWT_SECRET` is rejected at startup whenever authentication is enabled, whether or not `enable_jwt` is set. The reason: the node signs node-to-node tokens with the ES256 key regardless of `enable_jwt`, so an operator who still exports the secret expects it to matter, and silently ignoring it would leave them believing HS256 tokens are accepted. An empty or whitespace-only `PLEXSPACES_JWT_SECRET` (a `VAR=` placeholder in a compose file) counts as unset.

**Validation:**
- Startup validation (`validate_security_config`) skips everything when authentication is disabled. With authentication on it first rejects a leftover `PLEXSPACES_JWT_SECRET` (an "HS256 is not supported" error), then, when `enable_jwt` is true, requires an ES256 private key from `private_key_pem` / `private_key_file` or `PLEXSPACES_JWT_PRIVATE_KEY` / `PLEXSPACES_JWT_PRIVATE_KEY_FILE`. A `jwks_url` does not satisfy it.
- With authentication on and `enable_jwt: false` the validator asks for no key, but node startup still does (see **Startup**), so the key requirement holds in every authenticated configuration.
- If authentication is enabled and no persistent key is available the node does not start
- If `PLEXSPACES_DISABLE_AUTH=1` is set, auth is disabled (testing only)

**Multi-Node Clusters:**
All nodes in a cluster must share the same JWT signing key so tokens issued by one node are valid on all others. The default `scripts/server.sh` uses a shared path (`./certs/jwt-es256.pem`) regardless of port. In production, distribute the same PEM file to all nodes (via Kubernetes secrets, Vault, etc.) or set `PLEXSPACES_JWT_PRIVATE_KEY` from a shared secret store.

**The image is not secure by default; the deployment files are.** The container image ships with authentication **off** (`PLEXSPACES_DISABLE_AUTH=1`, `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` in the `Dockerfile`) for one reason: `docker run` on a laptop works without a key. That default is labelled as local-development-only in the `Dockerfile`, so anyone running the bare image, or a hand-written manifest that does not override it, gets an unauthenticated node. The shipped deployment files (`docker-compose.yml`, `k8s/*.yaml`) override it; `docker-compose.dev.yml` keeps it off on purpose and says so:

| File | Authentication | JWT key | Other |
|------|----------------|---------|-------|
| `docker-compose.yml` | `PLEXSPACES_DISABLE_AUTH=0`, public-bind opt-in `0` | `certs/jwt-es256.pem` bind-mounted read-only at `/app/jwt`; create it first with `openssl` (no CLI command generates the key) | named volume for `/app/data` |
| `k8s/deployment.yaml` | same, as container `env` | `plexspaces-jwt` Secret mounted read-only at `/app/jwt` | no seed nodes (pod names are not stable) |
| `k8s/statefulset.yaml` | same | same | seed nodes and `allow_insecure_node_transport: true` in its ConfigMap (see below) |

**StatefulSet transport: isolated cluster only.** The manifest leaves `runtime.security.mtls.inbound_tls` off, so the listeners accept plaintext only, and a node with authentication on and seed nodes refuses to start unless it dials peers over TLS or sets `allow_insecure_node_transport`. Outbound-only TLS would make every peer call fail (TLS to a plaintext listener), so the manifest uses the opt-in: the node token is sent in plaintext to the seed nodes. Use it only where the pod network is trusted, and put a service mesh or TLS sidecar in front of the nodes for transport security.

The overrides are explicit (`0`, not just omitted) because the image default would otherwise win. With the key missing the node refuses to start, which is the intended failure. Do not apply `k8s/secrets.yaml` over a Secret you have already filled in; create `plexspaces-jwt` with `kubectl create secret generic plexspaces-jwt --from-file=jwt-es256.pem` (`scripts/deploy-k8s.sh` checks the Secrets and never applies that file). The mounted key is group-readable (`defaultMode: 0440` with `fsGroup: 1000`) so the non-root user can read it, and the node accepts that mode without a warning. The release config embedded in each manifest is loaded by a test (`test_release_yaml_embedded_in_the_k8s_manifests_loads`); the manifests are otherwise not exercised against a cluster.

### Tenant Extraction (No Client-Sent tenant_id When Auth On)

When authentication is **enabled**:

- **HTTP**: The gateway validates the `Authorization: Bearer <token>` header and derives `tenant_id` (and optionally `roles`, `groups`, `is_admin`) from the JWT only. Path parameters or headers like `x-tenant-id` from the client are **not** used for tenant identity.
- **gRPC**: The gRPC auth layer sets `x-tenant-id` (and related headers) from the verified token only; handlers read them through `request_context_from_grpc_metadata`, which never takes the tenant from request labels when auth is enabled.

**`TupleSpaceService/Clear` is `TenantAdmin`.** It deletes every tuple of the caller's scoped space, a bulk destructive call, so only an admin of the tenant may make it; `Write`, `Read`, `Take`, `Exists` and the rest stay `Member`. Rejected: leaving it `Member` (any member could wipe the space everyone else coordinates through).

**HTTP routes follow the gRPC method policy.** `POST /api/v1/applications/deploy` and `DELETE /api/v1/applications/{application_id}` need a tenant admin, because the gRPC `DeployApplication` and `UndeployApplication` rows are `TenantAdmin` ("deploying code runs it on the node"). The routes do not keep their own rule: they ask the same policy table (`grpc_auth::policy_for` and `check_user_class`) with the claims the HTTP auth middleware verified, so the two entry points cannot drift. Non-admin is 403, no verified claims 401, no JWT key 503. Rejected alternative: a separate `is_admin` test in the route, which would drift from the table.

The same gate (`http_routes::policy_gate::authorize_caller`) guards **every** HTTP route that stands for a gRPC method with a non-`Member` row, and each route names its method in one table (`policy_gate.rs`) that the routers and the tests both read:

| HTTP route | gRPC method | Row | Who gets through (authentication on) |
|---|---|---|---|
| `POST /api/v1/applications/deploy`, `DELETE /api/v1/applications/{application_id}` | `DeployApplication`, `UndeployApplication` | `TenantAdmin` | tenant admin |
| `GET /api/v1/auth/users` | `ListUsers` | `TenantAdmin` | tenant admin (own tenant only) |
| `GET /api/v1/auth/tenants` | `ListTenants` | `TenantAdmin` | tenant admin (its own tenant) |
| `POST /api/v1/admin/tracing/enable`, `POST .../disable`, `GET .../status` | `EnableTracing`, `DisableTracing`, `GetTracingStatus` | `SystemOnly` | nobody: every JWT user, a tenant admin included, gets 403; only a node with authentication off serves them |
| `GET /api/v1/nodes` | `ListConnectedNodes` | `SystemOnly` | nobody (same as above) |

`SystemOnly` means "no user token", so a tenant admin is refused on the tracing routes exactly as it is over gRPC; there is no platform-operator role. Rejected alternative: letting a tenant admin toggle tracing over HTTP, which would give the HTTP port a capability the gRPC port withholds. Routes with a `Member` or `Public` counterpart (actors, API tokens, login, JWKS, static application files) need only the authentication middleware; `GET /metrics` has a `SystemOnly` gRPC counterpart (`MetricsService/GetMetrics`) but is deliberately different: it serves only the series labelled with the caller's tenant. The dashboard routes live in the dashboard crate and stand for `DashboardService`, whose rows are all `Member`. The blob REST routes run on their own server (`blob_http_router`), authenticate with `blob_http_router::authenticate` and stand for the blob service's `Member` rows; they are not in the route table. A test fails if a gated route's declared method is missing from the policy table or is a `Member` row, or if the gate's outcomes differ from the row. A gated handler reached without the middleware layer (no verified claims) answers 401: a missing layer fails closed, and router-level tests build each gated router with and without the layer. `/ws` is the exception: its handler does not check claims itself, so a router built without the layer does not answer 401 for it (the test only shows it is not refused as unauthorized). The tests of `node::http_assembly` run the node's real assembly (`all_http_routes` inside `with_gateway_auth`) with authentication on: no token is 401 on a gated route, the dashboard API and `/metrics`, a member on a `TenantAdmin` route is 403, and forged `x-tenant-id`/`x-admin` headers are replaced by the token's values.

#### WebSocket upgrade (`/ws`)

The upgrade is authenticated by the same middleware and the same `authenticate_claims` as every other route: the token comes from `?token=` (browsers cannot set headers on a WebSocket, so it wins over the header) or `Authorization: Bearer`; a session cookie is not accepted (a cross-site page could otherwise open a session with the user's cookie). A revoked API token is 401, a revocation lookup failure 503 (fail closed), an oversized credential 401. Rejected alternative: the handler validating the token itself, which would repeat revocation and the size bound.

**A `/ws` session ends with its token.** The token is verified at the upgrade, so the session carries a cutoff computed from the verified claims. At the token's `exp` (the deadline is an absolute timer instant fixed in the upgrade handler, from the node clock, so the handshake time does not delay it and clock steps after the upgrade do not move it; an `exp` already passed ends the session at once, one further than 30 years away is capped at 30 years; a frame handler or revocation lookup that is still running at `exp`, for example blocked on a full channel or a hung database, is dropped, so neither can keep the session open past it) the node sends a WebSocket close frame with code 1008 (policy violation) and reason `token expired`. A token with a `jti` (an API token) is also rechecked against the revocation list every 60 seconds (`WS_REVOCATION_RECHECK`, first check 60 s after the upgrade); a revoked token ends the session with code 1008 and reason `token revoked`. A revocation is therefore seen within 60 s plus the 5 s TTL of the revocation cache, less when it was made through the same node. A recheck that fails (database error) or cannot run (the node has no revocation list) keeps the session open and increments `plexspaces_ws_revocation_recheck_errors_total`: the upgrade already failed closed on the same lookup, and one database blip must not end every session of the node. Tokens without a `jti` (session tokens) are cut off at `exp` only. With authentication off there is no cutoff. Rejected alternatives: cutting off at `exp` only (a revoked API token, valid for months, would keep its session), and revalidating the token on every frame (a lookup per message). Cost: one cached lookup per `jti` session per minute (100,000 such sessions are 100,000 lookups a minute against a 5 s cache). Every session end is counted in `plexspaces_ws_sessions_closed_total{reason}`. Close code 1008 carries one of four reasons: reconnect (with a fresh token where the token is the cause) on `token expired`, `token revoked` and `stale session`; do NOT reconnect automatically on `session replaced` (another connection of the same user took the id, so two tabs would flap) or on `registration refused` (the id was invalid or taken). See [WebSocket](websocket.md#session-cutoff).

**`?token=` puts a bearer token in the URL.** URLs are logged by proxies, load balancers and access logs and can leak through referrers. Use `wss://`, issue short-lived tokens for WebSocket sessions, and scrub the `token` query parameter in proxy and access logs.

#### Deploy archives and actor headers

**Deploy zips are bounded by inflated bytes.** The 200 MiB total decompressed cap (equal to the upload limit) of `POST /api/v1/applications/deploy` is charged with the bytes actually inflated, because a zip header can declare a few bytes for an entry that inflates to hundreds of MiB and the node keeps every buffer. Each read stops one byte past the remaining budget; the declared size is only an early exit, and each buffer is reserved from the declared size but never beyond the remaining budget plus one byte, so memory held is the cap plus allocator slack. Unused entries (look-alikes of `app-config.toml`, files outside `static/`) are not inflated at all, and every entry name, used or not, is checked for path traversal. Rejected alternative: trusting the declared sizes. A zip with more than 10,000 entries is refused with `400` before any entry is read. The unpack runs on `spawn_blocking`, never on an async worker, and at most 4 deploys run past the upload at once; the slot is held until the deploy ends (the unpacked files stay in memory through registration and the deploy call) and a deploy that finds no free slot gets `503` with `Retry-After` immediately instead of queueing behind long inflates. Worst case for the deploy path is about 1.6 GiB (4 x input zip up to 200 MiB plus unpacked files up to 200 MiB); uploads in flight are not counted by the slot, each is bounded by the 200 MiB body limit, and the multipart read may briefly hold a second copy when the received buffer is shared. The entry-count check happens right after the archive is opened, so parsing a hostile central directory is not capped by it; the body limit and the slot bound that cost. Rejected alternative: unbounded concurrent unpacks.

**Actors never receive credentials.** The actor service copies the request headers into the actor message (`ActorServiceImpl::build_message_metadata`, shared by ask and tell, for the HTTP bridge and for direct gRPC `AskReply`/`SendMessage`), except `authorization`, `proxy-authorization`, `cookie`, `set-cookie`, the identity headers the gateway stamps from verified claims (`x-tenant-id`, `x-user-id`, `x-admin`, `x-user-roles`, `x-user-groups`, `x-node-caller`) and `x-plexspaces-call-kind`, compared case-insensitively. An actor can log, store or echo what it receives, so a bearer token or session cookie must not be among it, and it learns its tenant from the request context, never by re-reading a token or header. Rejected alternatives: an allow-list of forwarded headers, which would silently break actors that read application headers such as `content-type` or `x-request-id`; stripping only in the HTTP gateway, which would let a gRPC caller make an actor see a forged `x-admin`.

**Namespace authorization guard.** `crates/node/src/namespace_gate.rs` declares, for every gRPC method of the policy table, where its namespace is authorized: a named function (`Authorized`), a node-wide or system-only method with no namespace (`Exempt`, with a reason), a list that filters rows below the handler (`RowFilter`, not followed by the guard and covered by the service tests), an unimplemented method (`Stub(file)`, whose handler must do nothing but return `Status::unimplemented`, checked), or a method whose handler does not authorize the namespace it uses (`None`). The tests parse the sources with `syn` (a dev-dependency of the node crate only): the table equals `grpc_auth::classified_paths()` and, through the proto descriptor, every method of every mounted service has a row (a method added to a proto without one fails); every `Authorized` function is found as exactly one non-test item (a bare name such as `get`, `put`, `list`, `read` or `count` that matches two items fails closed) and contains a call of a shared rule or of its service chokepoint whose result is used. The shared rules are matched by call form: the free functions (`authorize`, `derive`, `authorize_embedded`, `authorized_request_context`, `listable_namespaces`, `authorized_blob_context`, ...) only as calls of a path and the `RequestContext` rules (`authorize_namespace`, `derive_in_namespace`, `can_see_namespace`) only as method calls, so an unrelated `x.authorize(..)` does not count. This check is a smoke check, not a proof: it shows that a call with the name of a shared rule is made and used, not that it receives the request's namespace; the behaviour is proven by the service tests (caller x own/other/empty). A result is used when it is the operand of `?`, returned, matched, or bound to a name that is read later (a comment, a string, `check(..);` and `let _ = check(..);` fail); every chokepoint itself uses a shared rule; every row marked system-only is a `SystemOnly` policy row (no `Member` or `TenantAdmin` method is marked so); the `None` and `RowFilter` sets equal pinned lists, so a method that gains or loses its authorization changes a list in the same commit; and every generated server constructed in the node crate (`new`, `from_arc`, `with_interceptor`, also inside `add_service!`) is a pinned mounted service with rows, and a mount the scan cannot read fails the test (the Firecracker service must stay unmounted). The request messages of `Exempt` and `None` rows that a user token can reach (not the system-only, stub and unmounted rows) are walked in the proto descriptor set (`plexspaces_proto::FILE_DESCRIPTOR_SET`, written by `buf build` in `make proto-buf`): any field with `namespace` in its name (`namespace`, `namespaces`, `allowed_namespaces`), a `tenant_id*` field (`tenant_id_filter`), `application_id`, `*actor_id*`, `labels`, `receiver_id` or `target` anywhere in such a request must be listed in `SCOPE_FIELD_EXEMPTIONS` with a reason (`SetUserGrants` and `CreateApiToken` carry the grant being stored or minted, `ListUsers` a tenant filter honoured for the system scope only). `crates/proto/tests/descriptor_tests.rs` compares the descriptor with the generated Rust by message names and service method names only (field names are not compared): a message or method of the descriptor that is not a generated struct or trait method fails, so a `descriptor.bin` that missed a regeneration of a new message or method is noticed, while a field added to an existing message is not; `make proto-buf` is therefore the only supported way to regenerate (see the proto crate README). The HTTP routes of the node's main router are declared in `http_routes/policy_gate.rs`: production code keeps only the path (and, for a gated route, the gRPC method) in `GatedRoute` and `OpenRoute`, and the unit tests keep a table with one row per route (what it stands for and its `HttpNs`: `Grpc(rows)`, `RowFilter` or `Exempt(reason)`). A test parses the node sources and fails when a path registered with `.route(policy_gate::X.path, ..)` is not in `GATED_ROUTES` or `OPEN_ROUTES` (a route registered with a literal path is not seen), another fails when a route has no row or a row has no route, and every route whose namespace is authorized by gRPC rows (`HttpNs::Grpc`) must name `Authorized` rows (and, for a gated route, its own method). Decisions: parse, do not match text (rejected: substring search accepts a comment or a dropped result); a runtime registry was rejected (it is the same discipline the table checks). No method is left without namespace authorization (the pinned `None` list is empty). `WasmRuntimeService/DeployModule` is `Exempt`, TenantAdmin only: the module cache is content-addressed (the SHA-256 of the module bytes) and node-wide, holds code and no tenant data, and its request has no namespace. A module is inert until an application carries it, and the confinement lives on the application (`allowed_namespaces`), so the cache needs no scope. The cache is bounded by entry count (1000) and by summed source bytes (`DEFAULT_MAX_CACHE_BYTES`, 1 GiB), least recently used evicted first, so a tenant admin cannot grow it without limit. Rejected alternative: keying the module store by tenant and namespace (it stores identical code once per scope and moves no authority, since the application grant is what confines the code).

**Blob namespace authorization.** The blob gRPC and REST servers authorize the request's namespace at one chokepoint (`plexspaces_blob::server::context::authorized_blob_context`) with the shared rule `RequestContextExt::authorize_namespace`: a request without the `AuthLayerApplied` marker is `Unauthenticated` (gRPC) or `401` (REST) whatever headers it carries; a missing or empty tenant is the same; the empty namespace (no `x-namespace`) is a scope of its own that only a wildcard grant or an admin may name, so a restricted token that names none, a namespace outside the grant, a second `x-allowed-namespaces` value or a non-text `x-namespace` is `PermissionDenied` (gRPC) or `403` (REST); with authentication off (as the marker says) the context is unrestricted and the grant and admin headers are not read. The node's blob HTTP middleware removes a planted marker and inserts the real one on both paths. Decision: the servers read the marker and the grant from the request; there is no `auth_enabled` constructor flag. Rejected alternatives: a flag per server (each copy could be wired wrongly) and a dependency of the blob crate on the actor crate (the marker and the `ALLOWED_NAMESPACES_HEADER` constant live in `plexspaces_common` instead). All six blob RPCs are `Authorized` rows of the guard.

#### Application registrations

Where a node or an application is reached is decided by the node, never by a tenant. The gRPC `ObjectRegistry.Register` and the WASM host `register` call the one predicate `plexspaces_actor::object_registrations::admit_tenant_registration`, with authentication on or off: a NODE row is refused (`PermissionDenied` / `invalid-input`); an APPLICATION row that names another node (by node id or gRPC address) is refused the same way; every row that passes is stored with the receiving node's own id and address, so an address that is merely equivalent to the node's (a path, a query, another scheme) is never stored in the caller's spelling, and an empty node id or address is filled the same way (the empty value is the caller's to leave out). A tenant-written address would redirect traffic, and the credentials that travel with it, to a host of the tenant's choice. The gRPC door skips the predicate only for the system scope (the nodes register themselves there); the WASM host applies it to every guest. Where each door gets "this node" from: the gRPC door from the node configuration (`NodeConfig.id` and `advertised_grpc_address`), the WASM host from the same node configuration, whose `id` and advertised address are carried by `WasmConfig` (`node_id`, `node_grpc_address`) into `HostFunctions` at instantiation, also for pooled instances. Without a node identity (no node configuration) both doors fail closed: the gRPC door answers `FailedPrecondition` and the WASM host refuses the row. The node table readers (`NodeRegistry`: list, lookup, the address-duplicate scan of a registration, the database sync, the heartbeat refresh and the namespace lookup; the node-id resolution of the service locator and the gRPC transport client, which return an address to dial; the heartbeat election ring and stale scan of the node; and the scheduler's `CapacityTracker`, list and single lookup) accept only rows of the system tenant (the empty tenant), through the one predicate `plexspaces_actor::object_registrations::is_system_node_row`, so a NODE row that reached the registry under a tenant is never read as a node, elected as a recorder, recorded against, or counted as capacity. Rejected alternatives: two predicates, one per door (the doors could disagree, for example on a node with authentication off), and overwriting both fields of an APPLICATION row without the check (it hides a malformed request instead of refusing it). The dashboard never dials the address of an application row (see [Services](services.md#peer-calls-node-table-and-scan-caps)).

#### Thin node registration

A `/ws` client proposes a name, never an identity. The node builds the id `thin:{tenant}:{client id}` from the tenant of the verified claims (a ULID stands in for an empty client id), and the ack (`assigned_node_id`) carries it, so a client learns its id from the ack. The node ignores the client's `node_address` (the stored address is always `ws://{id}`, and it is never dialed) and removes the client's `cluster` capability, which would choose the namespace the row is stored under. The session registry is keyed by the same id, so two tenants cannot collide on a client id.

Three rules enforce it. (1) `NodeRegistry::register_node`, `unregister_node` and `send_heartbeat` require that the context owns the node id: the system scope (`is_system_admin`) owns every id; a tenant owns only ids with its own `thin:{tenant}:` prefix, and a tenant registers thin nodes only. (2) No full node takes an id that starts with `thin:`, so a thin id never names a full node. (3) The object registry (`scope_registration`) refuses a NODE row unless the context is the system scope; `NodeRegistry` always persists through the system context, so the cluster's own nodes are unaffected. The by-id readers `lookup_node_in_object_registry` and `refresh_node_heartbeat_in_registry` also accept only system-tenant rows. The `NodeService` membership RPCs (`RegisterNodes`, `UnregisterNode`, `SendHeartbeat`, `DisconnectNodes`) run in the system scope, as `ConnectNodes` does: the method policy admits them to the system scope only (`SystemOnly`), and a node without authentication does not apply the policy, so any caller reaches them there, as it reaches every other method.

What the rules guarantee. A tenant member cannot register over `/ws` with `node_address` set to a host of its choice (the dashboard and the actor-service channel dial the address of a node row with delegated metadata, so such a row would redirect that traffic), and cannot register the id of a real node (the row would be overwritten and, when the session closed, `unregister_node` would remove the real node and mark every tenant's objects on it dead). With authentication off the tenant comes from the `x-tenant-id` header; it is validated with `validate_tenant_name(name, false)` (an empty header is allowed and gives `thin::{client}`), and an invalid value is a 400 at the upgrade, so a tenant name cannot contain `:` and forge another tenant's id prefix.

Validation of the client id. The client part is checked with `plexspaces_common::validate_node_client_id`, the scope-name rule (`[A-Za-z0-9._-]`, at most 128 bytes, not only dots; empty means a ULID). `:`, `@`, control characters and NUL are outside it. A bad id gets a `WsNodeRegisterAck` with `success=false` and an `error_message` (`invalid node_id: ...`, never echoing the id), then a close frame (1008); no session or node row exists afterwards.

Atomic registration and ordering. `WsRegistry::register_or_replace` claims the id with one `DashMap` `entry` operation, so of several concurrent upgrades with the same id exactly one is acked (or replaces a session of the same user) and the rest receive the duplicate error (code 9). Each session has a `session_id` (a ULID) and `WsRegistry::unregister(node_id, session_id)` removes only the entry of that session. One task per session registers the node in the `NodeRegistry`, waits for the session to end and unregisters it, so the two never run out of order; `close_session` cancels the session's pending asks, awaits that task, and only then removes the session from the `WsRegistry`, so a reconnect with the same id cannot register before the old unregistration finished and cannot be unregistered by it. Only the session itself removes its `WsRegistry` entry: through `close_session`, or, when its task panics or is aborted, through the `SessionEntryGuard` created as soon as the entry is registered (its `Drop` removes the entry of that session only, so a cancel during the ack send cannot leak it). Every frame handler and the revocation lookup race the end signal (`cut_off_by`), so a handler blocked on a full channel cannot hold a session the node already ended; a frame handler looks the session up by its `session_id`, never by `node_id` alone, so a handler of an ended session never acts on the session that holds the id now. The stale-session reaper (`scan_and_reap_stale`) only signals the session (`SessionLifecycle`, a `watch` channel on `WsSession`); the session loop then returns `CloseReason::Stale`, the handler sends close frame 1008 ("stale session") and runs the ordered close above. A reconnect therefore cannot be unregistered by the old session's close. Reconnects: `WsSession::user_id` holds the authenticated `sub` (none with authentication off); `WsRegistry::register_or_replace` lets the SAME user replace a live session (signal `Replaced`, close frame 1008 "session replaced", wait up to 40 seconds until the old session has unregistered, then register; the wait is the close flush 5 s + `ThinMembership::end` 25 s + a 10 s margin, and a session asked to end is not routable: `get_route` returns `None` for it while it still holds the id), refuses a different user or tenant and, with authentication off, always refuses. Two devices of one user that use the same sub and client id evict each other in turn (the winner of a concurrent replace is replaced next); give each device its own client id. Bounds: each `NodeRegistry` register or unregister call of a thin session takes at most 10 seconds and `ThinMembership::end` at most 25 (an abort after that), each timeout counted in `plexspaces_ws_thin_node_registry_timeouts_total{operation}` and logged as a warning, and a `ThinMembership` dropped before it reached its wait aborts its task, so a stuck registry cannot hold a session or its id forever. Rejected alternatives: the reaper removing the entry (a reconnect could then be unregistered by the old close), a `CancellationToken` (not a dependency of the node crate; a `watch` channel carries the reason as well), and letting any user of the tenant replace a session (a second user could take over the first one's asks).

Delivery to a thin node. `WsActorTransportClient` (the one transport every actor tell and ask to a remote node id passes) compares the tenant of the delegated call (`x-tenant-id` of the forwarded context) with the tenant of the session it routes through; another tenant, a missing tenant and a missing call kind are `PermissionDenied`, and only the node itself (an `internal` call, system scope) may deliver across tenants. The check applies only on a node that authenticates (the transport is built with the node's frozen `auth_disabled`): with authentication off every caller is one trust domain and the session's tenant is an unchecked `x-tenant-id` header (possibly empty) that need not equal the no-auth tenant of a caller, so nothing is refused. Rejected alternative: comparing tenants with authentication off too (every ask to a thin node of a development setup would be refused).

Why `unregister_node_impl` may mark objects dead by node id in the system scope: `admit_tenant_registration` stamps every row a tenant registers with the registering node's own id, and `register_node`/`unregister_node` require that the context owns the node id (`thin:{tenant}:` prefix), so a tenant cannot make a session's close mark another tenant's or another node's objects dead.

Liveness. A thin node's liveness is its socket (the `WsRegistry`); its registry row keeps the heartbeat of its registration (`send_heartbeat_impl` does not write it, for throughput). The stale-heartbeat scan therefore skips rows whose id starts with `thin:` (the id marks a thin node, never the address), so a long-lived session is never recorded against and marked DEAD, which would cascade to its objects.

Owner and startup sweep. A thin row stores the full node that holds its socket in `ObjectRegistration.owner_node_id` (empty for every other row; it lives in the stored registration, so no column is needed). Once at start, after the node registered itself and before it serves, the node removes the thin rows whose owner is itself (a restart; its sockets are gone), is empty, or is gone, and marks their objects dead. An owner is gone only when it has no node row that is not DEAD with a heartbeat within max(3 heartbeat intervals, 30 s), not the 1.5-interval election bound, and only when it is found so on two looks: the second look reads the owner row again one heartbeat interval after the first and nothing is deleted before it, because the owner's clock may lag this node's and one look could end a live session. A peer that heartbeats between the looks keeps its rows. Rows of this node or without an owner need no second look. A row written after the sweep started is skipped. Rejected: one look (a lagging owner would lose live sessions) and a fixed 3-interval bound (a short interval would make the bound shorter than ordinary clock skew). The startup waits at most one heartbeat interval, and only when a peer owner looked stale. Per row the row is unregistered first and the objects are marked dead second, so a failure in between never leaves dead objects behind a row that still shows the node connected; a retry tolerates the missing row. A peer that dies later leaves its rows until some node restarts; its own cascade marks only the objects. The DynamoDB round trip of `owner_node_id` is not verified (no conformance run). Rejected alternatives: no sweep (rows of a crashed node show a connected client forever), a periodic sweep (a recurring scan of every thin row for a case a restart already covers), refreshing thin heartbeats (one registry write per socket per interval, the cost this section avoids), deleting rows by age (a quiet live session would lose its row), and a dedicated column instead of the registration blob (a schema change on every backend for a field only the sweep filters on). A tenant sees only the thin nodes its own `thin:{tenant}:` prefix owns: `lookup_node` and `list_nodes` hide another tenant's thin ids, also when the target is written as an address (`ws://thin:{tenant}:{id}`, any case).

Session caps. Each node admits at most `max_thin_sessions_per_tenant` (default 256) concurrent `/ws` sessions per tenant and `max_thin_sessions` (default 4096) in all (`NodeConfig`, 0 selects the default). The slot is taken at the upgrade, before the handshake, and freed when the connection ends, so connections that never register count too. Over the tenant cap the upgrade is refused with HTTP 429, over the node cap with 503; `plexspaces_ws_upgrades_refused_total{reason}` counts both. At a cap, a user who holds a session may reconnect (the replacement takes over the old slot); a session that then replaces nothing and does not fit is refused after the handshake with `WsError` code 8 (resource exhausted, fixed message) and counted under the same reason, while a held node id keeps code 9 (already registered). Without a cap one tenant could register enough thin rows to fill the node table: the dashboard reads the whole table, and the thin rows would also crowd the address-duplicate scan of every registration. The dashboard's table limit counts full nodes only, and the duplicate scan pages to the end. Rejected alternative: no cap (bounded only by file descriptors and memory, which fail the whole node, not one tenant). A refusal is logged at debug only; the counter is the signal, so a client cannot flood the log.

Reconnect at the cap. The client id is known only after the handshake, so the upgrade cannot tell a reconnect from a new client. A user who already holds a session in the tenant gets a provisional slot (at most one per held session) that counts nothing; after the handshake a same-user replace makes the old session's counted slot pass to the new one when the old session leaves the registry (one atomic transfer, so the totals never change and no other upgrade can take the freed slot), and a provisional session that replaces nothing must fit the caps or it is refused. The node-wide cap is therefore a hard bound, and a different client id or another user is refused at the cap. A replace that times out leaves the old session's slot with it. Rejected: refusing at the cap (the owner's reconnect fails exactly while its stale session is still held) and counting both sessions (the caps would stop being a bound). With authentication off there is no user, so no provisional slot exists and every upgrade needs a free slot.

Rejected alternatives: keeping the client id and refusing duplicates only against the session registry (it knows nothing of full nodes); a lookup of the id in the node table at every upgrade to refuse non-thin nodes (a database read per connection at 100,000 connections; the reserved prefix makes the lookup unnecessary); a separate thin-node table (a second membership store).

#### Paging inputs

Paging inputs of the HTTP and gRPC lists follow one rule (unset or 0 is 100, above 1000 is capped, a negative limit or offset is refused); see [Detailed design: Paging](detailed-design.md#paging).

#### Auth layer marker

`AuthLayerApplied` (`plexspaces_common`) is inserted into the extensions of every request by the layer that stamps the identity headers: `node::grpc_auth` (gRPC), `node::blob_http_router::authenticate` (blob REST), `node::http_gateway::scoped_grpc_request` (the HTTP-to-gRPC bridges) and the dashboard's gRPC bridge; a request without it skipped the layer and is not authenticated, so every reader fails closed. One marker per request tells each service whether the layer authenticated it, so no service needs a frozen switch of its own. Rejected alternatives: an `auth_enabled` constructor flag per service (each copy could be wired wrongly) and an identity header (a client could forge it unless every layer strips it; an extension cannot cross the wire). `AuthLayerApplied::new` stays `pub` because the services of other crates stamp it in tests and a `pub(crate)` constructor cannot be called across crates; a `test-support` feature gate was rejected (the layers need the constructor in production, so it would need a second, ungated one). The tenant of `MetricsService.RecordMetric` and of the typed `Record*` RPCs is read from the request context built under the marker, like `GetMetrics`: a request without the marker is `Unauthenticated`, and under authentication a request without a tenant is refused instead of being counted under the no-auth tenant.

**Download header.** A downloaded blob's `Content-Disposition` is built by one function, `plexspaces_common::attachment_content_disposition` (RFC 6266 / RFC 5987), for the blob REST server and the dashboard download alike: the name (a blob name or, in the dashboard, the request's `blob_id`) is reduced to its last path segment, cut to 200 characters (`MAX_FILE_NAME_CHARS`, so the header stays bounded), and sent as a sanitised ASCII `filename` (every other character becomes `_`) plus a percent-encoded `filename*=UTF-8''...`, so a quote, CR/LF or non-ASCII byte can neither break the header nor inject another. Rejected alternative: interpolating the name into a quoted string.

**Apps-directory loader health.** The `wasm-apps-loader` readiness checker reports only the COUNT of applications not running (`N application(s) not running`), or `the apps directory loader did not complete` when the loader run itself failed; the tenant and application names and the causes are in the node log. The probe may be unauthenticated and is read by every tenant. Rejected alternatives: a capped list of names (still leaks other tenants' names) and the full list with causes.

The main HTTP router declares the same for its routes: the test table of `http_routes::policy_gate` gives every `GatedRoute` and `OpenRoute` an `HttpNs` (`Grpc(rows)`: the route reaches the service through the in-process gRPC bridge and the named rows are `Authorized`; `RowFilter`: the response is filtered by the caller's grant; `Exempt(reason)`), and the tests compare it with the gRPC table.

`scripts/hygiene-check.sh --check new-without-auth` lists every context built without the caller's grant (`new_without_auth`, `system_admin()`, `RequestContext::internal()`) in the non-test code of the services, dashboard, blob, node, scheduler, wasm-runtime, application, actor, channel, workflow, keyvalue and cli crates (a `conformance.rs` harness counts as test code), unless the statement carries a `// system-scope: <reason>` comment (an operation outside any tenant: sweeps, membership, startup) or a `// tenant-source: <where the tenant comes from>` comment (a context scoped from a stored row, a verified claim or the application's own deploy scope). The marker counts only inside a `//` comment and only with a reason. The comment covers the one statement it precedes (it ends where that statement's brackets close, so a call on a later line of a multi-line statement is covered and the next statement is not); a `#[cfg(test)]` `mod`, `fn` or `impl` is test code. The comment is the allow-list; there is no path allow-list. Rejected alternative: a path allow-list (it silently covers new code in an allowed file).

`make hygiene` runs `scripts/hygiene-check.sh --self-test` (the checks against fixture sources: positive, negative, comma continuation, match arm, `#[cfg(test)] fn`, and the gate itself) and then `--blocking`: the run fails on `new-without-auth`, `spdx`, `allow-no-reason`, `eprintln` and `doc-links`, and only prints the counts of `fn-length`, `test-time`, `bare-is-err` and `removed-names`. A check moves into `BLOCKING_CHECKS` when its backlog clears, so the gate tightens one check at a time. The target is part of the `all` chain (`proto build build-examples test test-examples hygiene`) and of the `ci` chain (`proto fmt-check lint test check-coverage hygiene`). Rejected alternative: blocking on everything at once (the open backlogs would keep the gate red from the first run).

#### Application service authorization

`ApplicationServiceImpl` (deploy, undeploy, start, list, status; deploy is served through the thin `ApplicationDeployServiceImpl`) has no admin check of its own, by design: authorization is enforced at its edges, the gRPC policy table (`grpc_auth`) and, for HTTP, `http_routes::policy_gate`. Rejected alternative: a check inside the service, which would need a "system caller" notion because the boot loader and tests call it with system contexts. Two tests keep the edges honest: `only_the_gated_edges_use_the_application_service` fails when a source file under `crates/*/src` outside the service starts using the type or the generated gRPC server without being listed (with its gate) in `APPLICATION_SERVICE_USERS`, and `the_application_service_has_no_unlisted_entry_point` fails when the service gains a `pub` or `pub(crate)` method that is not listed. Limits: `tests/`, `examples/` and `sdks/` are not scanned and macro-generated methods are not seen. The node builds ONE `ApplicationServiceImpl` and hands the same instance to the gRPC server and to the HTTP deploy routes (`DeployRouteState`), so the per-tenant metric-label bound (`BoundedScopes`) counts every transport; a service built per HTTP request would restart that bound on each call (rejected), and so would a second instance for HTTP, which doubles it (rejected). `no_grpc_server_is_mounted_directly_except_the_standard_health` keeps every gRPC server on `add_service!` (node-wide compression and the per-service message limit); `a_compressed_request_that_inflates_past_the_service_limit_is_refused` starts a node and shows that a compressed body that inflates past 5 MiB is refused with `ResourceExhausted` on `ApplicationService`.

**Scope headers fail closed.** Every HTTP-to-gRPC bridge (actors, deploy, nodes, WebSocket frames) builds `x-tenant-id` and `x-namespace` with one function (`http_gateway::scoped_grpc_request`). A value that is not a valid header (non-ASCII or control characters) is an `InvalidArgument` error (HTTP 400, or an error frame), never an empty or missing header, because the services read a missing tenant as unscoped. A `/ws` upgrade with authentication off and an invalid `x-tenant-id` is refused with 400. The same function forwards the caller's verified identity (user id, admin flag, `x-allowed-namespaces`) with `forward_identity`; see [Namespace authorization](#namespace-authorization).

**Static files.** `/apps/{tenant_id}/{app_id}/` (`index.html`) and `/apps/{tenant_id}/{app_id}/{*filepath}` share one file-serving path: canonicalize (async), then prefix-check against the application's directory, so a symlink or `..` that resolves outside it never serves the file. Such a path answers the same 404 with the same body as a missing one (the escape is logged at debug, without the requested path). Reason: a distinct status (403 for an existing path outside the directory) would let a caller probe which files exist on the node outside the application directory. Rejected alternative: 403 for an escape.

When authentication is **disabled** (e.g. `PLEXSPACES_DISABLE_AUTH=1`), the gateway may use a local default tenant for testing. Client-supplied tenant headers are not part of the public contract.

The middleware sets (from JWT only when auth on):

- `x-tenant-id`: From JWT `tenant_id` claim
- `x-user-id`: From JWT `sub` claim
- `x-user-roles`: Comma-separated from JWT `roles`
- `x-user-groups`: Comma-separated from JWT `groups`
- `x-admin`: From JWT `is_admin` claim. It marks an admin of the caller's own tenant, never a cross-tenant operator: it does not widen user, tenant, token, dashboard or registry queries beyond the tenant claim. Without auth the header is ignored.

**Admin scope.** There is exactly one cross-tenant scope, `RequestContext::system_admin()` (`is_system_admin()`: admin flag with no tenant). It can be built only by node-internal code or granted by a node running without authentication (for example the dashboard and the `/api/v1/auth/*` routes then act as the system scope because there is no tenant identity to protect). A tenant admin can list, update, mint tokens for and revoke tokens of its own tenant only; naming another tenant is `PERMISSION_DENIED` (gRPC) / `403` (HTTP), and a record of another tenant is reported as not found. Minted API tokens never carry more privilege than the user they are minted for. There is no platform-operator role for cross-tenant administration with auth enabled. Isolation errors name only the caller's own tenant: they never reveal the id of the tenant that owns the actor or that a spec asked for. The dashboard's node views (`GetNodes`, `GetNodeDashboard`) show an authenticated caller only the node's resource use (CPU, memory, uptime): live-actor, message, shard and connected-node counters span every tenant and the cluster name is topology, so they are zeroed outside the system scope.

### Token Validation

JWT tokens are validated against:

1. **Algorithm**: Pinned to the configured key type (ES256). The token’s `alg` header is not trusted (algorithm confusion prevention).
2. **Signature**: Verified with the EC public key.
3. **Expiration**: `exp` is checked (tokens are rejected when expired).
4. **Issuer and audience**: not checked. The validator disables audience validation and does not check `iss`, so the `issuer` and `allowed_audiences` settings have no effect (see the config block above). Isolation rests on the signature (only tokens signed with the node's key are accepted) and on the `tenant_id` claim.
5. **tenant_id**: Must be non-empty in claims for request context creation.

Node-to-node tokens (the node token used over TLS between nodes) are separate: they are validated with a fixed issuer and audience.

### Tenant Rules

- Every request belongs to a non-empty tenant. With authentication enabled it comes from the verified credentials; with authentication disabled it is the constant `NO_AUTH_TENANT_ID` (`default`) unless the request names one. Scoped storage (journal, channels, key-value, blobs, task router) and the actor factory reject an empty tenant.
- The one empty-tenant context is `RequestContext::system_admin()` (`is_system_admin()`): an admin context with no tenant or namespace, for node-internal cross-tenant scans (heartbeat sweeps, scheduler, node-death cascades, node and object registry discovery). It is the **only** context that crosses tenants in the object registry: the `x-admin` header / `is_admin` claim marks an admin *of the caller's tenant* and never widens a registry query beyond it (a tenant-A admin cannot discover tenant B). A request-derived context always carries a tenant (the tenant claim is required with auth, the no-auth tenant is substituted otherwise), so it can never be the system scope. Never build it from client input.
- A WASM guest cannot choose its tenant or namespace: the host ignores the `context` argument of its host calls and uses the tenant and namespace the actor was deployed under. A WASM instance without a deploy-time tenant is not created.
- **An application's tenant is the registering caller's** (`ApplicationManager::register(ctx, app)`). A native application whose spec names no tenant is stamped with the tenant of the caller's `RequestContext` (its actors are spawned in that tenant); a spec that names the SAME tenant is accepted; a spec that names ANOTHER tenant is refused with an `ApplicationError::ConfigError` that names both tenants, and nothing is registered. It is never silently overridden (that would hide the mismatch) and never silently honoured (a caller could deploy into a tenant it is not). The same rule as registering a virtual actor, and the same refusal as spawning an actor for another tenant above. A WASM application takes the tenant through `set_tenant_namespace` as before.
- File-copy deploys take their tenant from `tenant_id` in `app-config.toml` (`default` with authentication disabled); with authentication enabled a file deploy without one is rejected.

### Example JWT Token (Claims)

```json
{
  "sub": "user-123",
  "tenant_id": "tenant-456",
  "roles": ["admin", "user"],
  "groups": ["ops"],
  "is_admin": true,
  "namespaces": ["staging", "prod"],
  "exp": 1735689600,
  "iat": 1735603200
}
```

### Auth Error Messages and Local Testing

When a request is rejected due to missing or invalid auth, the response body includes an actionable hint:

- **HTTP 401 (Unauthorized)**: Missing or invalid JWT. The message is one of three stable reasons: `missing credential`, `invalid credential` (bad signature or format, a node token used as a user token, no `tenant_id`) or `expired credential` (expired, or `nbf` still in the future). It carries no environment hint and no `jsonwebtoken` error text, which would help a guesser tell a wrong key from a malformed token; the detail goes to a debug log (`credential rejected`, fields `kind` and `detail`). Rejected alternative: keeping the detail for friendliness, which leaked library internals to unauthenticated callers. User tokens are checked with `exp` and `nbf` and a 60 s clock-skew leeway (`USER_TOKEN_LEEWAY_SECS`); a token without `nbf` is accepted. Node tokens keep zero leeway because their minter backdates `nbf`.
- **HTTP 503 (Service Unavailable)**: Auth is enabled but no JWT key is configured (or an API token's revocation status cannot be checked). The gateway message reads "Auth enabled but JWT key not configured. Set PLEXSPACES_JWT_PRIVATE_KEY_FILE. For local testing, set PLEXSPACES_DISABLE_AUTH=1."; the other 503 bodies (`http_jwt`, actor routes) say only "Auth enabled but JWT key not configured".

**Local testing without auth:**

```bash
export PLEXSPACES_DISABLE_AUTH=1
cargo run -p plexspaces-cli -- start --node-id test-node --listen-addr 0.0.0.0:8093
```

Then call HTTP or gRPC without a token (when the node is configured to allow it).

## OAuth/OIDC Authentication

### Overview

PlexSpaces supports OAuth 2.0 / OpenID Connect (OIDC) for user authentication. Users authenticate via any OIDC-compliant provider (Google, Okta, Auth0, Keycloak, etc.), and PlexSpaces issues a one-hour session JWT stored in the HttpOnly cookie `plexspaces_token` (`SameSite=Lax`; with an `https://` `redirect_uri` the cookie is also `Secure` and `SameSite=Strict`).

### How It Works

```
Browser                PlexSpaces Node              OIDC Provider
  │                        │                            │
  │  GET /api/v1/auth/oidc/login                        │
  ├───────────────────────►│                            │
  │                        │  302 Redirect to provider  │
  │◄───────────────────────┤                            │
  │                        │                            │
  │  (User authenticates at provider)                   │
  │────────────────────────────────────────────────────►│
  │                        │                            │
  │  GET /api/v1/auth/oidc/callback?code=...&state=...  │
  │◄────────────────────────────────────────────────────│
  ├───────────────────────►│                            │
  │                        │  Exchange code for tokens  │
  │                        ├───────────────────────────►│
  │                        │◄───────────────────────────│
  │                        │                            │
  │                        │  Extract claims, upsert user/tenant
  │                        │  Issue session JWT (1 h TTL)
  │  Set-Cookie: plexspaces_token=<JWT>; HttpOnly       │
  │◄───────────────────────┤                            │
  │  302 → /dashboard      │                            │
```

### Configuration

The block lives under `runtime.security` of the release config (`release-auth.yaml` is a complete example):

```yaml
runtime:
  security:
    disable_auth: false
    oidc:
      enabled: true
      discovery_url: "https://accounts.google.com/.well-known/openid-configuration"  # blank: PLEXSPACES_OIDC_DISCOVERY_URL
      client_id: "YOUR_CLIENT_ID"        # blank: PLEXSPACES_OIDC_CLIENT_ID
      client_secret: "YOUR_SECRET"       # blank: PLEXSPACES_OIDC_CLIENT_SECRET
      redirect_uri: "http://localhost:8091/api/v1/auth/oidc/callback"  # blank: PLEXSPACES_OIDC_REDIRECT_URI
      scopes: ["openid", "email", "profile"]
      tenant_claim: "hd"                 # userinfo claim that maps to the tenant slug
      admin_groups: ["platform-admins"]  # stored user groups that grant admin privilege
      default_tenant_id: "acme"          # Fallback when tenant_claim is absent (not "default": reserved when auth is on)
      group_namespaces:                  # user group (stored on the user, not an IdP claim) -> namespaces (names or "*"); optional
        platform-admins: ["*"]
        dev-team: ["staging", "dev"]
    jwt:
      enable_jwt: true
      private_key_file: "./certs/jwt-es256.pem"  # blank: PLEXSPACES_JWT_PRIVATE_KEY_FILE; or private_key_pem / PLEXSPACES_JWT_PRIVATE_KEY
      issuer: "plexspaces"               # Not enforced on validation
```

### Environment Variables

| Variable | Description |
|----------|-------------|
| `PLEXSPACES_OIDC_DISCOVERY_URL` | OIDC discovery URL (read only when the config value is blank) |
| `PLEXSPACES_OIDC_CLIENT_ID` | OAuth client ID (read only when the config value is blank) |
| `PLEXSPACES_OIDC_CLIENT_SECRET` | OAuth client secret (read only when the config value is blank) |
| `PLEXSPACES_OIDC_REDIRECT_URI` | Redirect URI (read only when the config value is blank; default `/api/v1/auth/oidc/callback`) |
| `PLEXSPACES_JWT_PRIVATE_KEY` | Inline ES256 PEM private key (preferred) |
| `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | Path to ES256 PEM file (generated if missing, only on a node without seed nodes) |
| `PLEXSPACES_DISABLE_AUTH` | Set to `1` to disable all auth (dev only; on a non-loopback bind it also needs `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`) |

### Provider Examples

**Google Workspace:**
```yaml
oidc:
  discovery_url: "https://accounts.google.com/.well-known/openid-configuration"
  tenant_claim: "hd"    # Google hosted domain → tenant slug
  scopes: ["openid", "email", "profile"]
```
Setup: [Google Cloud Console](https://console.cloud.google.com/apis/credentials) → Create OAuth 2.0 Client ID → Add redirect URI.

**Okta:**
```yaml
oidc:
  discovery_url: "https://YOUR_ORG.okta.com/.well-known/openid-configuration"
  tenant_claim: "org"
  scopes: ["openid", "email", "profile", "groups"]
```

**Auth0:**
```yaml
oidc:
  discovery_url: "https://YOUR_DOMAIN.auth0.com/.well-known/openid-configuration"
  tenant_claim: "org_id"
  scopes: ["openid", "email", "profile"]
```

**Keycloak (self-hosted):**
```yaml
oidc:
  discovery_url: "http://localhost:8180/realms/plexspaces/.well-known/openid-configuration"
  tenant_claim: "org"
  scopes: ["openid", "email", "profile"]
```

### User → Tenant Mapping

When a user authenticates via OIDC:

1. The `tenant_claim` (e.g., `hd`, `org`, `org_id`) is read from the provider's userinfo response (fetched with the access token).
2. `get_or_create_tenant(slug)` creates the tenant if it doesn't exist (idempotent upsert).
3. `get_or_create_user(email, tenant_id)` creates or updates the user record.
4. A session JWT is issued with `tenant_id`, `sub`, `roles`, `is_admin` and `namespaces`, and stored as an HttpOnly cookie.

If the `tenant_claim` is absent from the userinfo response, the `default_tenant_id` from config is used.

### Admin Detection

Users are granted admin privileges when their **stored user groups** (set with `SetUserGrants`, not the IdP's groups claim) include any group listed in `admin_groups`:

```yaml
oidc:
  admin_groups: ["platform-admins", "infra-team"]
```

The `is_admin` flag is stored on the user record and included in all session JWTs.

### Namespace Mapping

The `namespaces` claim of a session JWT is the user record's `allowed_namespaces` **united** with the namespaces that `group_namespaces` maps from each of the user's **stored groups** (the `groups` of the user record, not the IdP's groups claim; `provision_user` stores none from the IdP), sorted, duplicates removed. It is computed at every login and **not stored**: changing a mapping or a user's groups takes effect at the next login, and the user record stays the only persisted grant. A user with no `allowed_namespaces` and no mapped group gets a token that reaches no namespace. Entries are validated and normalized (sorted, deduplicated, `"*"` subsumes names) when the release file is loaded; an invalid entry stops startup with an error naming the first bad group in sorted order. Syncing the user's groups from an IdP groups claim is not provided.

#### Changing a user's grants (`SetUserGrants`)

A user's `roles`, `groups` and `allowed_namespaces` are privileges (they feed `admin_groups`, `group_namespaces` and the token cap), so they are changed only by the admin RPC `UserService.SetUserGrants`, policy `TenantAdmin`; `UpdateUser` (member-level, so an account owner can edit itself) does not carry them and edits only display name, avatar and, for admins, the admin flag. `GetOrCreateByEmail` can set them for a **new** user but is `SystemOnly`: account provisioning runs in process during OIDC login and no remote caller reaches it.

`SetUserGrants` is reachable over gRPC only. The proto `http` annotation declares `PUT /api/v1/auth/users/{user_id}/grants`, but the node mounts no such REST route (the auth router serves `GET` users and tenants, API tokens, JWKS and OIDC login).

- **Replace semantics**: each list replaces the stored one; an empty list clears it. Namespaces are validated (`validate_namespace_entries`) and stored normalized.
- **Who may call**: an admin of the user's tenant (the system scope may name any tenant). A user of another tenant is reported as `NotFound`; a non-admin, the account owner included, gets `PermissionDenied`.
- **Caps**: every namespace must be covered by the caller (`cap_requested_namespaces` with the user's tenant), so a grant never exceeds the granting side and never crosses tenants; an over-grant is `PermissionDenied`. A tenant admin holds every namespace of its own tenant, so within a tenant the cap only bites for a granter that is not a full tenant admin or sits in another tenant. Roles and groups carry no privilege in code beyond the OIDC mappings above and are validated for shape only (at most 64 entries, 128 bytes each, no empty entry, no `,` or control character because the lists travel comma-joined in the `x-user-roles` / `x-user-groups` headers).
- **Token revocation**: after the update the user's active API tokens whose namespaces are no longer covered by the user's grant (a `"*"` covers all; an admin user covers all) are **revoked** through the revocation cache, immediately on this node and within the cache TTL (5 s) on others. This runs on every call, not only when the set shrank, so a retry after a failed revocation finishes the job; tokens without namespaces are left alone. The response reports `revoked_api_tokens`.
- **Session JWTs are not revoked**: a login token already issued keeps its namespaces until it expires (one hour); only API tokens are revocable. An API token minted without `namespaces` carries none and reaches none, since the layers enforce the claim: mint it (CLI, script or API) with `namespaces`.

---

## API Tokens (Programmatic Access)

### Overview

API tokens provide long-lived programmatic access for CI/CD pipelines, scripts, and SDKs. They follow the GitHub Personal Access Token (PAT) pattern:

- **Format**: a signed ES256 JWT, the same token type as a session JWT, with the token's id as `jti`, the scopes as `roles` and the capped namespaces as `namespaces`
- **Storage**: the `api_tokens` row holds the metadata (id, owner, tenant, name, id prefix, scopes, roles, namespaces, expiry, admin flag, last use); the signed token itself is returned once at creation and is not stored. There is no hash column: the token is a signed JWT whose `jti` is the row's `token_id`, so the id is the lookup key (rejected: a `token_hash` column that only repeated the id). The `token_hash` column was dropped from the original `018_api_tokens` schema in place, so **an existing database must be recreated**
- **Last use**: each request authenticated with an unrevoked API token calls `record_use`, a conditional `UPDATE` that sets `last_used_at` only when it is empty or older than 60 s, so a busy token causes at most one write a minute and otherwise one cheap statement per request. It runs best effort after the revocation check: a failure is logged (`auth.api_token.record_use_failed`) and never fails the request, and a revoked token is never recorded. Rejected: a write per request, and a fire-and-forget task (it would drop the failure log's ordering and the node has no similar spawned work on this path)
- **Display**: the token is shown exactly once at creation time
- **Validation**: the signature and expiry are verified like any JWT, then the `jti` is checked against the revocation record in `api_tokens`; a token that cannot be proved unrevoked is refused

### Creating API Tokens

**Via Dashboard:**
Visit `/dashboard/tokens` → Click "Create Token" → Set name, scopes, roles, and TTL → Copy the plaintext token immediately.

**Token roles.** `CreateApiTokenRequest.roles` (gRPC) and `roles` in the `POST /api/v1/auth/tokens` body (the page has a roles field and, for admins, an "Admin token" checkbox) set the token's roles, which become the JWT `roles` claim; the `admin` role makes the token an admin token (`is_admin`). Empty roles give a regular token. Decision: a token carries only roles its creator holds, and `admin` only when the creator is an admin of the tenant (`grant_token_roles`, shared by both doors; `PERMISSION_DENIED` / `403` otherwise), so a regular user creates regular tokens and never an admin one, while an admin creates either. Minting for another user keeps the existing cap: the token is never more privileged than that user. Scopes stay on the row and are not part of the JWT. The roles are bounded (16 entries of 1 to 64 characters `A-Z a-z 0-9 . _ -`).

**First user.** The first user created in a tenant is its admin; the check is part of the `INSERT`, so two simultaneous first logins cannot both (or neither) become admin. Later users are regular until an admin changes them with `UpdateUser`. With authentication off every caller is an admin and none of this applies.

**Via API (with session JWT or existing API token):**
```bash
curl -X POST http://localhost:8091/api/v1/auth/tokens \
  -H "Authorization: Bearer <session-jwt-or-api-token>" \
  -H "Content-Type: application/json" \
  -d '{"name": "ci-pipeline", "scopes": ["read", "write"], "namespaces": ["staging"], "ttl_seconds": 7776000}'
```

`namespaces` follows the [minter cap](#jwt-claims-http-and-grpc): omitted means the token reaches no namespace, and an entry the caller (or the target user, when `user_id` names another user) does not hold is a `403`. An invalid entry is a `400`.

Response:
```json
{
  "token_id": "01J...",
  "name": "ci-pipeline",
  "scopes": ["read", "write"],
  "namespaces": ["staging"],
  "token": "eyJhbGciOiJFUzI1NiIs...",
  "expires_at": 1795000000
}
```

An empty `scopes` defaults to `read` and `write`.

`ttl_seconds` defaults to 90 days and must lie between 1 second and 365 days; any other value is a `400` (a larger or negative value would overflow the expiry arithmetic or mint an effectively immortal token).

### Using API Tokens

Pass the token as a Bearer token in the `Authorization` header:

```bash
# List users
curl -H "Authorization: Bearer eyJhbGciOiJFUzI1NiIs..." \
  http://localhost:8091/api/v1/auth/users
```

### Token Lifecycle

| Operation | Endpoint | Method |
|-----------|----------|--------|
| Create | `/api/v1/auth/tokens` | POST |
| List (own tokens) | `/api/v1/auth/tokens` | GET |
| Revoke | `/api/v1/auth/tokens/{token_id}` | DELETE |

### Security Properties

- **`is_admin` snapshotted at creation**: The token carries the admin status of the user at creation time. If a user is later demoted, existing tokens retain their original privilege level (revoke and re-create to reflect new permissions).
- **The signed token is never persisted**: the database holds metadata only, so a database leak does not yield usable tokens.
- **Scoped**: Tokens carry explicit scopes (e.g., `read`, `write`), which travel in the `roles` claim.
- **Namespaces snapshotted at creation**: the capped namespace list is stored in `api_tokens.namespaces_json` and signed into the token. User grants live in `users.allowed_namespaces_json`. Both columns were added to the original `016_users` / `018_api_tokens` schema files in place (no migration), so **an existing database must be recreated**.

### Unified Auth Design

All three authentication methods produce the same downstream `JwtClaims` interface (the proto message `plexspaces.security.v1.JwtClaims`; the token payload is its JSON form and its rules are the `JwtClaimsExt` trait):

```
┌──────────────────────────────────────────────────────────┐
│                    Incoming Request                        │
│                                                          │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────────┐  │
│  │ Session JWT │  │ API token   │  │ Node token      │  │
│  │ (cookie:HTTP)│ │ (Bearer JWT)│  │ (gRPC peers)    │  │
│  └──────┬──────┘  └──────┬──────┘  └────────┬────────┘  │
│         │                │                   │           │
│         ▼                ▼                   ▼           │
│  ┌──────────────────────────────────────────────────┐    │
│  │              JwtClaims (uniform)                  │    │
│  │  sub, tenant_id, roles, groups, is_admin         │    │
│  └──────────────────────────────────────────────────┘    │
│         │                                                │
│         ▼                                                │
│  ┌──────────────────────────────────────────────────┐    │
│  │           Downstream Handlers                     │    │
│  │  (auth-method-agnostic, same code path)           │    │
│  └──────────────────────────────────────────────────┘    │
└──────────────────────────────────────────────────────────┘
```

---

## Testing Authentication

### Development Mode (Auth Disabled)

For local development, disable auth entirely:

```bash
export PLEXSPACES_DISABLE_AUTH=1
cargo run -p plexspaces-cli -- start --node-id dev-node --listen-addr 127.0.0.1:8091
```

Disabled authentication is accepted on a loopback address only. To listen on another address (`0.0.0.0` in a container or on a development LAN) also set `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1` (or `allow_unauthenticated_public_bind: true` under `runtime.security`); the node then starts with a warning in the log. Without it the node refuses to start with an error naming the setting. See [Node-to-Node Authentication](#node-to-node-authentication).

All endpoints return data as superadmin — no login or token needed:

```bash
curl http://localhost:8091/api/v1/auth/users
curl http://localhost:8091/api/v1/auth/tenants
curl -X POST http://localhost:8091/api/v1/auth/tokens \
  -H "Content-Type: application/json" \
  -d '{"name": "test-token"}'
```

### Testing OIDC Login Flow

1. Configure OIDC provider credentials (see [Provider Examples](#provider-examples) above).
2. Start the node with auth enabled.
3. Open browser: `http://localhost:8091/api/v1/auth/oidc/login`
4. Authenticate with your provider.
5. Verify redirect to `/dashboard` with session cookie set.

### Testing API Tokens End-to-End

```bash
# 1. Create a token (requires active session or auth disabled)
TOKEN_RESPONSE=$(curl -s -X POST http://localhost:8091/api/v1/auth/tokens \
  -H "Content-Type: application/json" \
  -d '{"name": "e2e-test", "scopes": ["read","write"], "ttl_seconds": 3600}')

PLAINTEXT=$(echo "$TOKEN_RESPONSE" | jq -r '.plaintext')
TOKEN_ID=$(echo "$TOKEN_RESPONSE" | jq -r '.token.token_id')

# 2. Use the token (the token list is open to any authenticated user)
curl -H "Authorization: Bearer $PLAINTEXT" \
  http://localhost:8091/api/v1/auth/tokens

# 3. List tokens
curl -H "Authorization: Bearer $PLAINTEXT" \
  http://localhost:8091/api/v1/auth/tokens

# 4. Revoke the token
curl -H "Authorization: Bearer $PLAINTEXT" \
  -X DELETE http://localhost:8091/api/v1/auth/tokens/$TOKEN_ID

# 5. Verify revoked token is rejected (should return 401)
curl -H "Authorization: Bearer $PLAINTEXT" \
  http://localhost:8091/api/v1/auth/tokens
```

### Testing Access Control

```bash
# Non-admin user: the user list is a TenantAdmin method (same as gRPC ListUsers)
curl -H "Authorization: Bearer $USER_TOKEN" \
  http://localhost:8091/api/v1/auth/users
# → 403

# Tenant admin: sees the users of its own tenant only
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  http://localhost:8091/api/v1/auth/users
# → Returns the users of the token holder's tenant (paginated)

# Tenant admin asking for another tenant (refused):
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  "http://localhost:8091/api/v1/auth/users?tenant_id=other-tenant"
# → 403 (only the system scope of a node without authentication may name another tenant)
```

### Dashboard UI Testing

With the node running, visit:
- `http://localhost:8091/dashboard/tokens` — Create, view, and revoke API tokens
- `http://localhost:8091/dashboard/users` — Browse users and tenants with pagination

---

## Tenant Isolation

### RequestContext

All operations require a `RequestContext`:

```rust
use plexspaces_actor::RequestContext;

// Create context from request
let ctx = RequestContext::new("tenant-123".to_string())
    .with_namespace("production".to_string())
    .with_user_id("user-456".to_string());

// Pass to repository/service
let result = repository.get(&ctx, "resource-id").await?;
```

### Repository Pattern

All repository methods require RequestContext:

```rust
#[async_trait]
pub trait BlobRepository {
    async fn get(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        blob_id: &str,
    ) -> BlobResult<Option<BlobMetadata>>;
}
```

### Service Layer

All service methods require RequestContext:

```rust
impl BlobService {
    pub async fn upload_blob(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        name: &str,
        data: Vec<u8>,
        // ...
    ) -> BlobResult<BlobMetadata>;
}
```

### SQL Query Patterns

All SQL queries automatically filter by tenant_id and namespace:

```sql
-- ✅ Correct: Filters by tenant_id and namespace
SELECT * FROM blob_metadata
WHERE blob_id = $1 AND tenant_id = $2 AND namespace = $3

-- ✅ Correct: Admin/internal context with empty namespace (skips namespace filter)
SELECT * FROM blob_metadata
WHERE blob_id = $1 AND tenant_id = $2
-- Note: Namespace filter skipped when ctx.should_skip_namespace_filter() is true

-- ❌ Wrong: Missing tenant_id filter
SELECT * FROM blob_metadata
WHERE blob_id = $1
```

### Namespace Filtering

Repository lookup methods (read-only operations) support conditional namespace filtering:

- **Normal Contexts**: Always filter by both `tenant_id` and `namespace`
- **Admin/Internal Contexts with Empty Namespace**: Skip namespace filtering to allow cross-namespace queries

```rust
// Check if namespace filtering should be skipped
if ctx.should_skip_namespace_filter() {
    // Admin or internal context with empty namespace
    // Query without namespace filter (cross-namespace query)
    sqlx::query("SELECT * FROM kv_store WHERE tenant_id = ? AND key = ?")
        .bind(ctx.tenant_id())
        .bind(key)
        .fetch_optional(&pool)
        .await?
} else {
    // Normal context - filter by namespace
    sqlx::query("SELECT * FROM kv_store WHERE tenant_id = ? AND namespace = ? AND key = ?")
        .bind(ctx.tenant_id())
        .bind(ctx.namespace())
        .bind(key)
        .fetch_optional(&pool)
        .await?
}
```

**Important**: Write operations (put, delete, update) always filter by namespace to maintain data isolation.

### Tenant Validation

Services validate tenant_id matches:

```rust
// Repository validates tenant_id matches context
if metadata.tenant_id != ctx.tenant_id() {
    return Err(BlobError::InvalidInput(
        "Metadata tenant_id does not match context"
    ));
}
```

### WASM Guests: Scope, Sender and Outbound HTTP

A WASM guest does not choose the tenant or the default namespace of a host call. Every host call
(key-value, blob, locks, process groups, registry, channels, durability) takes its tenant and
default namespace from the application's deployment; the `tenant-id`/`namespace` of a WIT context
and of registry request messages are ignored, and a registry `register` naming another namespace
is refused. The namespace is the application's and is shared by all of its actors. Messages a
guest sends always carry the actor's own id as sender; a sender id in a guest request is
overwritten. Scoping is backed by authorization: the host builds its context with
`RequestContext::deployed_code`, so a guest that names an actor or a group member by a canonical
id of a namespace outside the application's grant is refused (see
[Namespaces confine API callers and deployed code](#namespaces-confine-api-callers-and-deployed-code)).

`host-http.http-fetch(link-name, ...)` goes through the node-wide `runtime.service_links`, which
carry operator credentials (bearer tokens, API keys). An actor may only use the links its
application declares in `ApplicationSpec.required_service_links`; every other link, and every
link when none is declared, is refused before any network call (typed error
`service link '<name>' is not declared by this application`).

A link can also be restricted to tenants: `allowed_tenants` on the link
(`runtime.service_links[].allowed_tenants`, a list of tenant ids; **empty means every tenant**)
is checked twice. Deploy is rejected (`FAILED_PRECONDITION`) when the application declares a link
whose list excludes its tenant, and `http-fetch` re-checks on every call with the tenant the
application was deployed under (never one named by the guest), so a restriction added later
also applies to applications that are already running (typed error `service link '<name>' is
not available to this tenant`).

The outbound client (`plexspaces-http-client`, see its [README](../crates/http-client/README.md))
treats the guest's request as untrusted:

- **Headers**: the guest cannot set `Host`, `Authorization` (denied even when the link sets no
  credentials of its own), `Proxy-Authorization`, `Connection`, `Transfer-Encoding`,
  `Content-Length`, `Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `X-Original-URL`,
  `X-Rewrite-URL`, `X-HTTP-Method-Override`, `Via`, `Expect`, hop-by-hop headers, or any header
  the link itself sets (API keys). This is a denylist rather than an allowlist so guests keep
  `Content-Type`, `Accept` and their own `x-*` headers. A link header (`default_headers`, API
  key, bearer token) that is not a valid HTTP header makes the node fail at startup instead of
  silently dropping a credential.
- **Paths**: `path_and_query` is limited to 8 KiB, may not contain control characters, a `..`
  segment (also written percent-encoded or with `\`), an encoded `.`, `/`, `\` or `%` in the path
  (`%2e`, `%2f`, `%5c`, `%25`, which a peer or proxy might decode a second time) or a `;` path
  parameter. The query string is not restricted beyond control characters.
- **Redirects** are followed only within the link's own origin **and base path** (a link whose
  base URL is `https://api.example.com/v1` never follows a redirect to `/admin`); anything else
  is returned to the guest as the 3xx response. Request and response bodies are capped at
  16 MiB.
- **Timeouts**: when the link's policy sets none, a request times out after 30 s and a
  connection attempt after 10 s.
- **Circuit breaker**: one breaker per link is shared by every tenant using it, so a guest must
  not be able to open or wedge it. Requests are validated before the breaker is consulted
  (a malformed request neither counts as a failure nor uses a half-open probe slot); a 4xx
  answer other than 408 and 429 does not count as a link failure (the peer answered; 5xx, 408
  and 429 do); and every admission ends in a verdict or gives its probe slot back, including
  when the call is cancelled.
- The tracing span logs only the first 128 characters of the path, never the query string.
- **Credentials** come from the environment variables a link names (`api_key_env_var`,
  `bearer_token_env_var`). A variable that is unset or empty fails the node at startup with
  an error naming the link and the variable (never a value), so a link never sends requests
  without the credential the operator configured. A link with `optional_credential: true` (for links not every deployment uses, such as an LLM API) starts anyway, logs a warning, and fails every call with an error naming the variable until it is set. Every link header value is marked sensitive.

**SSRF trust model.** A guest never supplies a destination: it names a link, and the base URL
of every link is operator configuration (a userinfo, query or fragment in it is refused). The
client adds no address filtering of its own, so the operator is trusted to point a link only
at hosts the node may reach. Beyond that choice the client limits what a response or a
redirect can do: redirects are followed only within the link's own scheme, host, port and base
path (anything else is returned as the 3xx, so credentials never travel to another host or API
area); the client ignores proxy environment variables and configuration (`no_proxy`); a
response body is capped at 16 MiB; and the path the guest supplies is validated as above.
Rejected alternative: a deny-list of private address ranges in the client (it would not stop
DNS rebinding, and a link to an internal service is a legitimate configuration).

There is no per-actor "capabilities" allow-list: the guest's reach is the set of host
interfaces the host links plus the declared links.

`forward` is a plain send: the receiver sees the forwarding actor as the sender. A guest cannot
name another actor as the sender (the receiving side derives tenancy and routing from it), so
the `original-sender` argument is only logged, truncated, at debug level.

**An application is its `application_id`.** The deploy RPC and the HTTP route authorize the
`application_id` against the caller's grant; the application's name, namespace, registry key,
behavior-class owner and unregister entry all come from that one value. `DeployApplicationRequest`
has no `name`, and the HTTP route ignores a `name` multipart field: a second identity would let a
deployer granted only `mine` name another namespace and run in it. The application manager has
one key, (tenant, `application_id`), and no alias lookup by name; the module's name and version
are derived from `application_id` and the request's `version`. Rejected: an optional display
label (a second identity to keep equal, with a rule for a mismatch).

**A deploy refuses a duplicate before it compiles.** The deploy checks the id against the
manager first and answers `ALREADY_EXISTS` before the module is compiled or cached. The runtime
keys modules by content hash, so a refused duplicate never replaces the running module either.
An internal failure of the module deploy or of the registration answers with a fixed text; the
cause is logged.

**Undeploy cleans up before it removes, and is cancel-safe.** `ApplicationManager::unregister`
claims the entry by moving it to `Stopping` under the table lock (a concurrent deploy or second
unregister of the same id is refused), runs the cleanup (behavior classes, namespace state,
registrations, files), removes the registry entry, and only then removes the table entry. A guard
settles the state unless the unregister completed: once the cleanup has begun, a cleanup or a
registry removal that fails, or a caller that drops the call (client disconnect, timeout), leaves
the application `Failed` with `CleanupFailed`. It is not restartable (part of what it owned may be
gone), an unregister is allowed and finishes it, and it is never stuck in `Stopping`. Rejected:
restoring the previous state (a half-cleaned application would look startable), and removing the
entry first (a concurrent deploy of the same id would be
wiped by the cleanup, and a failed cleanup could not be retried).

**`DeployModule` answer.** The module cache is keyed by content hash; a module that is
already cached answers exactly like a fresh deploy (success and the hash), so the answer never
reveals whether another caller deployed the same bytes. Rejected: reporting "already deployed"
(a probe for the content of other tenants' modules).

**Two caller predicates.** `RequestContextExt::is_restricted` is authentication on and the
context neither admin nor internal: it decides what a caller may learn (the remote hop text). `is_scoped_to_tenant` is
authentication on and not the system scope: a tenant admin is still scoped, so it decides what
a caller may reach (deploy seed nodes, the object registry's own-tenant scope). Rejected:
one predicate for both (it would either unscope tenant admins to other tenants' data or show
them the unredacted transport text).

**Behavior classes are scoped.** A deployed application registers each behavior class of its
supervisor tree in the node's behavior registry under (tenant, namespace, class). A spawn
(`spawn_actor`, `spawn_actors`, `create_shard_group`, restart, virtual-actor reactivation) looks the
class up in the spawn's own tenant and namespace only, so a guest can never reach a class another
application registered elsewhere; a class of another scope answers like an unknown one. A second
application registering the same key is refused (the deploy fails; its earlier registrations are
rolled back), the same application registering again (restart, redeploy) replaces its entry, and
undeploy removes the application's entries. The instance takes its tenant and namespace from the
spawn scope; its grant is the one of the application that owns the key. Rejected alternative:
refusing a duplicate class name node-wide while keeping one shared name space, which leaves a
confused-deputy spawn of another application's class by name. The `ServiceLocator` creates and
owns the node's ONE `BehaviorRegistry`, so applications that register at once share it and keep
their classes (rejected: a registry created lazily by whichever application registers first, a
creation race that loses the first application's classes). A child whose class nobody
registered fails the application start and the error names the class (rejected: skipping the
child silently, which starts an application without the actors its spec promises, and a proto
flag that marks native applications as allowed to skip).

**Elastic pools.** Pools are scoped by (tenant, namespace, name) as the behavior registry is:
`ElasticPoolService` takes the caller's request context on every call (a guest's is its deployed
scope), a pool's workers are spawned and stopped in that scope, a checkin is accepted only with the
checkout id its worker was handed out under, and `runtime.pool_quota` bounds the pools and workers
of one scope. Definitions are node-level templates, so a guest cannot choose a behavior class or a
size; over gRPC only a tenant admin may create, resize, drain or delete a pool. Design: [detailed design](detailed-design.md#elastic-pool).

**Transactions and streaming.** `TransactionFacet` and `StreamingFacet` scope every call by the actor's tenant and namespace (the attach context, never the facet config), and refuse an unknown config key. Transactional keys live under their own prefix in the tenant's key-value space; a `name_prefix` or `key_prefix` is a naming partition, not an access boundary. The channel crate's errors carry no backend text to callers (`ChannelServiceError` shows "Internal error"; the detail is logged once).

**Secrets.** `runtime.secrets` names one provider and the secret names each tenant may read; the
node always wraps the provider in an allow-list, so an ungranted name is "not found", the same
answer a missing one gets (no probing). The SECRETS facet reads only the actor's own tenant,
exposes `get` and nothing else (no list, no write), and a `Secret` prints as `Secret(***)` and is
wiped on drop. The directory provider resolves every path and refuses one that leaves the tenant's
directory; the environment provider is a startup snapshot (wiped when the node drops it, but the process environment stays readable in `/proc/<pid>/environ` and is inherited by children, so prefer the directory provider for high-value secrets). Limits and shapes (prefix `A-Z0-9_`, absolute directory path, grant counts) are enforced at startup by `provider_from_config`, which both the YAML and the Rust config paths go through. Design: [detailed design](detailed-design.md#secretsfacet).

### Persisted Applications

Applications deployed through the API are stored under the configured
`runtime.wasm_apps_directory` **per tenant**: `<wasm_apps_directory>/<tenant>/<application_id>/`
holding `app.wasm` and `application-spec.toml` (which records the owning `tenant_id`). Tenant and
application id come from requests, so every path is built from validated names
(`plexspaces_common::validate_application_id` / `app_storage_dir`: at most 128 bytes,
`[A-Za-z0-9._-]`, never only dots) and removal re-checks that the directory's canonical location is
exactly `<canonical base>/<tenant>/<application_id>` before deleting anything (a symlinked
directory is refused). The same validator serves HTTP deploy, gRPC deploy, undeploy and the
startup loader. Consequences:

- Undeploy removes only the caller's tenant directory; another tenant's application of the same
  id is untouched. An id such as `../x`, an absolute path or `..` is rejected with
  `INVALID_ARGUMENT` before anything is purged or deleted.
- Undeploy falls back to the "stateless" cleanup (purge of the application's namespace state,
  registrations and files) **only** when the application manager reports the application as not
  found for this tenant; any other stop failure leaves the application registered and its files
  in place. A stateless undeploy of an application the tenant has no state, registration or
  directory for returns `NOT_FOUND`.
- The startup loader reads `<tenant>/<application>/` and rejects an entry whose
  `application-spec.toml` names a `tenant_id` different from its tenant directory (a spec
  without one takes the directory's tenant). Symlinked directories and invalid names are skipped.
- `application-spec.toml` is written with a TOML serializer (never by string concatenation), so a
  hostile version, seed node, argument or facet value cannot inject keys such as `tenant_id`; a
  version containing control characters is rejected at deploy time.
- An upload whose `app-config.toml` does not parse is a `400`: it is not replaced by the
  default spec, which would silently drop its supervisor tree and `required_service_links`.
- **Layout**: only `<wasm_apps_directory>/<tenant>/<application_id>/` is read; a flat
  `<wasm_apps_directory>/<application_id>/` directory is ignored. An application must be in its
  tenant directory
  (`mkdir -p apps/<tenant> && mv apps/<application_id> apps/<tenant>/`) or deployed through the API. Static
  files uploaded with an application live in `<tenant>/<application_id>/static` and the
  files are served at `/apps/<tenant>/<application_id>/`: the URL carries the tenant, so two
  tenants can deploy the same id and neither can take over the other's URL (rejected: a node-wide
  `/apps/<application_id>/` bound to the first tenant, which let a tenant squat a name). A deploy
  writes its static files to a staging directory and swaps them in only when the deploy
  succeeded; a failed redeploy leaves the running files as they were.

### Application seed nodes

`ApplicationSpec.seed_nodes` makes the node dial the listed addresses at deploy time, so it is
the address of an outbound connection chosen by whoever deploys. Decision: a deploy that arrives
through the API (a request the auth layer processed) may name only addresses the operator vetted in
`SecurityConfig.application_seed_node_allowlist` (`runtime.security` in the release file, exact
`host:port` text, validated at startup). Any other address is refused with `PERMISSION_DENIED`
naming the address, unless the caller is a system administrator or the node runs with
authentication off (there is no tenant boundary to protect); the operator path (the apps-directory
loader, release config) still connects to anything. The list is empty by default, so a node
that sets nothing refuses every tenant `seed_nodes`. Multi-node applications and the example
`test.sh` scripts therefore need their peers listed once by the operator (`release-auth.yaml`
lists the localhost nodes 8091 to 8094). The origin is
typed: the `DeployApplication` RPC REQUIRES the auth-layer marker and answers `UNAUTHENTICATED`
without it (fail closed), the apps-directory loader calls its own method with the spec and tenant
(never a request), and both feed `DeployOrigin::{Api(ctx), Operator}` into `authorize_seed_nodes`,
which runs before anything is registered or dialled. A missing marker is never read as "operator".
No token can be a system administrator (a request-derived context always carries a tenant), so
giving a test token more roles does not open `seed_nodes`; the allow-list does.
Rejected alternatives: inferring the operator from a missing marker (one request that skipped the
layer would become the operator), accepting
only addresses of registered nodes (the registry holds addresses peers announced, not
addresses an operator vetted), refusing every tenant `seed_nodes` (multi-node applications could
not be deployed through the API), letting a tenant admin name any address (an outbound-connection
choice for every tenant admin), and silently ignoring the field
(the deployer would believe the application is clustered).

## Local Testing

### Disabling Auth for Tests

For integration tests or local development, you can disable auth:

```bash
export PLEXSPACES_DISABLE_AUTH=1
cargo run -p plexspaces-cli -- start --node-id test-node --listen-addr 127.0.0.1:8093
```

Or in Docker/Compose (the node listens on `0.0.0.0` inside the container, which needs the explicit opt-in):

```yaml
# docker-compose.test.yml
services:
  plexspaces-node:
    environment:
      - PLEXSPACES_DISABLE_AUTH=1  # Only for integration tests / local dev
      - PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1  # Required: non-loopback bind without auth
```

**WARNING**: Never disable auth in production!

### Integration Test Setup

```rust
use plexspaces_actor::RequestContext;

#[tokio::test]
async fn test_blob_operations() {
    // Create test context
    let ctx = RequestContext::new("test-tenant".to_string())
        .with_namespace("test".to_string());
    
    // Test operations
    let metadata = blob_service.upload_blob(
        &ctx,
        "test.txt",
        b"test data".to_vec(),
        None, None, None, HashMap::new(), HashMap::new(), None
    ).await.unwrap();
    
    // Verify tenant isolation
    let data = blob_service.download_blob(&ctx, &metadata.blob_id).await.unwrap();
    assert_eq!(data, b"test data");
}
```

### Security Test Examples

```rust
#[tokio::test]
async fn test_tenant_isolation() {
    let ctx1 = RequestContext::new("tenant-1".to_string());
    let ctx2 = RequestContext::new("tenant-2".to_string());
    
    // Upload blob for tenant-1
    let metadata = blob_service.upload_blob(
        &ctx1, "test.txt", b"data".to_vec(),
        None, None, None, HashMap::new(), HashMap::new(), None
    ).await.unwrap();
    
    // Try to access from tenant-2 (should fail)
    let result = blob_service.download_blob(&ctx2, &metadata.blob_id).await;
    assert!(result.is_err()); // Should be NotFound or AccessDenied
}
```

## Best Practices

### Secret Management

1. **Never hardcode secrets** in config files
2. **Use environment variables** for all secrets
3. **Validate secrets** are not in config files (automatic)
4. **Rotate secrets** regularly
5. **Use secret management** (Vault, AWS Secrets Manager, etc.) in production

### Certificate Rotation

1. **Set rotation interval** in config
2. **Monitor certificate expiration**
3. **Update object-registry** when rotating
4. **Graceful rotation** (old certs valid during transition)

### Multi-Tenant Security

1. **Always use RequestContext** - never bypass tenant isolation
2. **Validate tenant_id** at service boundaries
3. **Filter by tenant_id** in all SQL queries
4. **Audit tenant access** (log tenant_id in all operations)
5. **Test tenant isolation** in integration tests

### Audit Logging

All operations should log tenant_id:

```rust
tracing::info!(
    tenant_id = %ctx.tenant_id(),
    namespace = %ctx.namespace(),
    blob_id = %blob_id,
    "Blob accessed"
);
```

**Audit log (not provided).** The only audit trail is the structured `tracing` output above. `security.proto` keeps `AuditLogEntry`, `GetAuditLogsRequest` and `GetAuditLogsResponse` as a draft contract, but no RPC serves them and nothing writes entries. A real audit log would have to be append-only and per-tenant, record who / what / when / outcome, and have a retention policy and a tenant-scoped query API; the draft fields are not a stable contract. The earlier `AuthenticateService*` / `AuthenticateApi*` drafts were deleted: tokens are signed JWTs validated by the tower layer (see [User API Authentication](#user-api-authentication-jwt)), so there is no authentication RPC.

### Security Headers (Set by Middleware from the verified JWT Only)

When auth is enabled, these headers are set **only** by the gateway/middleware from the validated JWT; client-sent values are overwritten or removed:

- `x-tenant-id`: Tenant identifier (from JWT `tenant_id`)
- `x-user-id`: User identifier (from JWT `sub`)
- `x-user-roles`: Comma-separated roles (from JWT `roles`)
- `x-user-groups`: Comma-separated groups (from JWT `groups`)
- `x-admin`: Admin flag of the caller's own tenant (from JWT `is_admin`); ignored when auth is disabled
- `x-request-id`: Request ID for tracing (generated)

### Error Handling

Security errors should not leak information:

```rust
// ✅ Good: Generic error message
return Err(BlobError::NotFound(blob_id));

// ❌ Bad: Leaks tenant information
return Err(BlobError::InvalidInput(
    format!("Blob belongs to tenant-{} but you are tenant-{}", ...)
));
```

## Middleware and Observability

### Route tables

Every crate that registers HTTP routes declares them as a table of `plexspaces_common::RouteDecl { method, path, access, handler, source }` with `RouteAccess::{Public { reason }, Authenticated}`: `DASHBOARD_HTTP_ROUTES` (`crates/dashboard`, 12 public pages and assets, 20 `/api/v1/dashboard/*` rows), `BLOB_HTTP_ROUTES` (`crates/blob`, 2 rows, declared in `blob/src/server/http_axum.rs`) and `NODE_PUBLIC_ROUTES` (`crates/node/src/http_gateway.rs`, the 7 public routes the node registers). The node's other routes are listed in `http_routes::policy_gate`; checked only by `assert_unique`, the policy-gate tests and the live assembly test. The OIDC login and callback rows are public but not registered in that test's router (no OIDC configured), so their check there is vacuous; a `registered_when` field for routes that exist only for some nodes comes with the node table, because the OIDC rows exist only when OIDC is configured. A route scope field and an admin access level are not part of the rows: no check gives them a meaning yet, and they return with the node-table migration and their enforcement. `plexspaces-grpc-middleware` registers no route of its own and a test keeps it that way: the scan covers every registration kind (`route`, `nest`, `nest_service`, `merge`, `route_service`, `fallback`, `fallback_service`) and fails on any outside a documented per-file allowlist (the node's merges, the gRPC HTTP server's `merge` and `fallback_service`). The public-handler lint only checks the handler itself for helper leaks; the live-router test cannot see a helper that reads state headers. Only a `Public` row skips authentication; the gateway reads these rows (`http_gateway::public_routes`), so there is one definition of what is public. Rules: the same method and path is declared once, a `HEAD` is the `GET` of its row, an authenticated row starts with `/api/` or is `/metrics` or the WebSocket upgrade, and a public row may be anywhere (the logout is public).

What the tests prove, in order of strength:
- **The live router is the guarantee.** Through the real gateway, a `Public` row answers without a token and every other row answers 401 (`crates/node/src/node/http_assembly.rs`, `route_tables.rs`; the blob table against the blob router in `blob_http_router.rs`). A row the router lacks fails there.
- **The source scan keeps the tables complete.** `plexspaces_test_utils::route_scan` reads the production code of a source file with `syn` (comments, strings and `#[cfg(test)]` code are not registrations; macro bodies are read; `Router::route(r, path, h)` counts) and the table must equal what it finds, in both directions, with the method and handler of each row. A route path that is a variable, or a macro that registers a route and cannot be parsed, fails the test instead of passing it. Every file under `crates/*/src` that registers a route must belong to a crate with a table or to the node (until it migrates).
- **The handler-name lint is secondary.** A public dashboard handler must not name `State`, `HeaderMap`, `Extension`, `dashboard_request` or `caller_of`. Documented limit: it does not follow a helper the handler calls, so a name used only inside a helper is not seen; the live-router test is what protects a page that would leak data.

Rejected alternatives: one central list of routes in the gateway (every crate would have to edit it, and a route a crate adds is invisible to it until someone remembers), and runtime-only checks (a route registered but never requested would pass).

### Slow clients

The main port and the blob REST port bound what a slow client can hold:

- **Head:** 10 s to send the HTTP/1 request head or the HTTP/2 preface, then the connection is closed (slow-loris).
- **HTTP/2 silence:** a connection silent for `runtime.grpc.keepalive_interval_seconds` is pinged and closed when the ping is not acked within 20 s.
- **REST body:** a request body of the REST and blob routes may stall at most 30 s between frames. gRPC and WebSocket traffic is exempt (long idle streams are legitimate).
- **Connections:** at most `runtime.grpc.max_connections` per listener; at the limit the node stops accepting and clients wait in the kernel backlog (`plexspaces_http_connection_limit_reached_total`).

Design and rejected alternatives: [detailed design](detailed-design.md) "Accept loop and request-head bound".

### Failed-auth limiter

A node with authentication on counts failed authentications per client address and answers an address that used up its failures before it reads the token: HTTP and `/ws` get `429` with `Retry-After` (the rest of the window), gRPC gets a trailers-only `ResourceExhausted`. The code is `crates/node/src/failed_auth_limiter.rs`; the limits are constants (`FAILED_AUTH_MAX` 10 failures per `FAILED_AUTH_WINDOW` 60 s fixed window, `FAILED_AUTH_MAX_KEYS` 10,000 addresses, least recently used evicted), not configuration.

- **What counts.** A bad-signature or bad-format token (user or node token), a revoked token, and a failed OIDC callback (a `state` or `code` the caller made up: `InvalidState`, `TokenExchange`). Expired-but-validly-signed tokens (real clients whose token ran out), requests with no credential, 403, 429 and 503, and provider or server faults in the OIDC callback do not. A token that arrives in the `plexspaces_token` session cookie is never counted, whatever its fault: a browser resends it by itself and it goes stale when the signing key rotates, so it is not a guess (rejected: counting it, which would lock out every browser behind one NAT after a rotation). The same token in an `Authorization` header counts. The auth layers decide, with a typed `JwtRejection` kind from the validators and a `CountedAuthFailure` marker on the response (HTTP gateway, gRPC guard, node tokens, OIDC callback); the limiter never reads a status code or a message.
- **Peer nodes.** A peer node whose signing key does not match (a key rotation in progress) sends node tokens that fail as bad signatures. They count like any other, so the peer's address is blocked after 10 of them for the rest of the window; roll keys so the nodes agree within that bound.
- **Who is keyed.** The socket peer (`ConnectInfo`, inserted per connection by the node's accept loop, `http_serve`), IPv4-mapped IPv6 peers as their IPv4 form, other IPv6 peers by their /64 and also by their /48. A request with no peer address (an in-process caller; not possible on the served listeners) is passed and counted in `plexspaces_auth_limiter_unkeyed_requests_total{reason="no_peer"}`; rejected: refusing it (it would break in-process callers for no gain).
- **Trusted proxies.** `X-Forwarded-For` is read only when the peer is inside `runtime.security.trusted_proxies` (IPs or CIDRs, parsed by `plexspaces_common::TrustedProxies`, a bad entry stops startup). Entries are read right to left; the first one that parses (`ip`, `ip:port`, `[v6]`, `[v6]:port`) and is not a trusted proxy is the client, and entries to its left, which the client wrote, are never parsed. All header lines count as one list. `Forwarded` and `X-Real-IP` are ignored. When the peer is a trusted proxy and no client resolves (no header, or only proxies or garbage), the request is neither counted nor blocked (`..._unkeyed_requests_total{reason="proxy_without_client"}`); rejected: keying on the proxy, which makes every client behind it share one count and lets one attacker lock them all out. A client resolved to loopback is exempt from counting and blocking.
- **Loopback proxy hazard.** A reverse proxy on the same host connects from loopback. If it is not listed in `trusted_proxies`, every client looks like loopback, which is exempt, and the limiter is off. List it (for example `["127.0.0.1"]`); the node warns at startup when the list is empty.
- **Bound.** A request reserves a slot under the limiter's lock when it is checked. Two separate limits apply: counted failures are capped at 10 per window per IPv4 address or IPv6 /64 (100 per /48), and undecided requests (admitted, the auth layer has not yet decided) at 64 (`FAILED_AUTH_MAX_IN_FLIGHT`) per IPv4 address or IPv6 /64 only, so N parallel bad tokens pass at most 10 + 64 per window (all 64 when they are undecided together). The slot is held until the auth layers report their decision through the typed `AuthDecision` request extension, whose receiver is the named `AuthDecisionSink` trait (rejected: a type-erased closure); a decision is "accepted" or "refused" with or without a counted failure, and the gRPC, HTTP and blob layers report it. The limiter's implementation, `DecisionSink`, is a wrapper around the reservation because the metric label needs the request's surface (`http`, `grpc`, `ws`), which the reservation does not carry. The slot is not held until the response ends: any number of authenticated slow calls behind one gateway, NAT or peer address pass. A request that never reaches a decision (cancelled, answered by a handler that marks its own response) gives the slot back when it ends or is dropped, and a request cancelled before its decision is not counted as a failure. A request on a path that reports its decision immediately (a public route, a node with authentication off, an unmatched URL, a WebSocket upgrade) holds its slot only until that report, so such a request is not bounded after the decision; this is a decision, not a gap: those paths do no credential work for the limiter to bound. Rejected: holding the slot until the response ends (an address running more than 64 slow authenticated calls would be refused), and a per-key open-request allowance only for keys with failures (the bound fails at the first burst). The /48 aggregate counts failures only: an allowance held there would let many /64s of one site starve each other, and one /64 already bounds its own open requests. Rejected: the allowance on every key. The slot turns into a failure when the response is marked, and is given back when it is not or when the request is cancelled. Rejected: counting open requests toward the 10-failure cap (ten concurrent good requests behind one NAT address would lock it out), and checking first and counting at the response (all N parallel requests pass the check). The `embedded` blob backend serves its own port (`blob_http_port`) from the embedded object store, outside this limiter and the node's HTTP authentication; token guessing there is the object store's concern, and the other backends' REST listener shares the one budget.
- **IPv6.** A host controls a whole /64, so the key is the /64. A host that rotates its /64 meets the /48 aggregate: `FAILED_AUTH_MAX_PER_PREFIX_48` (100) failures per window for all /64 networks of one /48. Trade-off: carriers that put many customers in one /48 (NAT64, 6to4) share the aggregate; 100 leaves them room.
- **Window.** A fixed window per key, starting at its first counted failure; `Retry-After` is the rest of the window rounded up to whole seconds. Trade-off: a client can make 10 failures just before the window ends and 10 just after, 20 in a short span; rejected: a sliding window or token bucket (more state per key for the same order of bound). A window found over, or one that starts after the clock's `now` (clock stepped back), is dropped and the keys gauge follows.
- **Placement.** One outermost layer over the whole app (outside the in-flight count), so HTTP, gRPC and `/ws` share one count per address. The blob REST listener (its own port) is wrapped with the same instance, so token guessing there draws on the same budget (rejected alternative: a limiter of its own, which would give an attacker a second budget). The refusal carries no CORS headers; for gRPC-Web the refusal is HTTP 200 with the status in headers like native gRPC. A node with authentication off installs no layer. With authentication on and `trusted_proxies` empty the node logs one warning at startup.
- **Caveats.** The state is per node: an attacker spread over N nodes gets N x 10 failures. Clients behind one NAT or one unconfigured load balancer share a count, so one of them can lock the others out for up to a minute: behind a load balancer set `trusted_proxies`. The exemption is loopback only: a client certificate under inbound mTLS only gates the connection and is never an identity, so there is no mTLS peer to exempt.
- **Rejected alternatives.** Shared state in the database: every failure would become a write, so the limiter itself would be the denial-of-service vector. Per-identity lockout: a failed credential has no trustworthy identity, so it enables lockout of a victim and user enumeration. The `governor` keyed limiter: a token bucket, no cap on keys, and its own clock instead of the injected one.

Metrics: [Authentication and authorization](metrics.md#authentication-and-authorization).

### HTTP Gateway (JWT)

When auth is enabled the HTTP gateway is **default deny**: its JWT middleware (`http_auth_middleware`) authenticates every registered route except the `Public` rows of the route tables (see "Route tables" above), each with a reason. A route is matched by METHOD and by the pattern it was registered with (axum `MatchedPath`), exactly and never by path prefix, so a route or a method added later is protected until someone declares it (`RouteAccess::Public { reason }` of a `RouteDecl`; a `HEAD` is the `GET` of the same route; the reasons are logged once when the gateway is assembled). On a public route every client-supplied identity header (the `IDENTITY_HEADERS` list of the gRPC middleware) and the call-kind header are removed before the handler runs, since no verification stamps them there; the gRPC guard strips the same list (`strip_identity_headers` in `crates/node/src/grpc_auth.rs`). The list: `/`, `/.well-known/jwks.json`, `POST /api/v1/auth/logout` (a state change is not a `GET`, so a link or image cannot trigger it; the dashboard calls it with `fetch`), `/api/v1/auth/oidc/login`, `/api/v1/auth/oidc/callback`, the dashboard pages (`/dashboard`, `/dashboard/node/{node_id}`, `/dashboard/metrics`, `/dashboard/metrics/{node_id}`, `/dashboard/application/{name}`, `/dashboard/tenant/{tenant_id}`, `/dashboard/users`, `/dashboard/tokens`), the three dashboard assets under `/static/` and the application content routes (`/apps/{tenant_id}/{app_id}`, `/apps/{tenant_id}/{app_id}/`, `/apps/{tenant_id}/{app_id}/{*filepath}`). `/metrics` and `/ws` are not on it. The gateway serves no `/health`, `/ready` or `/favicon.ico` route; a gRPC health probe uses the gRPC health service, not this layer. A URL no HTTP route matches has no pattern. `all_http_routes` registers no fallback (a test checks it: the assembled routes alone answer 404), but in the real server (`GrpcHttpServerBuilder::build`) the HTTP routes' fallback hands only gRPC requests (content type `application/grpc*`) to the tonic router and its `grpc_auth_middleware`: an unknown URL there is answered with HTTP 200 and `grpc-status: 7` (an unclassified method is refused before the credential is read), identical with no token, a bad token and a valid token, so it never tells a caller whether a credential would have been accepted. Any other unknown URL is a plain 404, the same with or without a credential (test `an_unknown_path_is_a_404_for_http_and_the_grpc_guard_for_grpc`, through `seal_grpc_http_server`). Rejected alternative: merging the two routers, which answered a plain browser request with a gRPC refusal. The no-pattern branch of `http_auth_middleware` is therefore not reached for an unknown URL in the real server (it stays as a fail-safe). The dashboard pages are static HTML and their data calls go through `/api/` with the session cookie; the `/apps/` routes stay public until per-application authentication exists, and every response of them carries `Content-Security-Policy: sandbox allow-scripts; frame-ancestors 'none'`, `Referrer-Policy: no-referrer` and `X-Content-Type-Options: nosniff` (see "Deployed app pages" below; the three header sets of this node and its blob and dashboard downloads come from `plexspaces_common::response_headers`, and a blob download carries `Content-Security-Policy: sandbox` with `nosniff`). A page deployed under `/apps/` is untrusted content: a token typed into it can be read by that page. With authentication off every route is open, but the gateway, the blob router and the unmatched-URL branch still remove every privilege header (`x-admin`, roles, groups, `x-node-caller`, the namespace grant and the call kind; `strip_privileged_headers` derives the set from `IDENTITY_HEADERS`, so a new identity header is stripped by default) and, on a route that is not public, keep only the tenant and user headers a caller declares for itself (a public route strips those too, as it does with authentication on); an anonymous client cannot claim admin or a node call. Rejected: stripping nothing and stripping the tenant too (local development scopes its requests by it). The dashboard crate registers no fallback or nested service. Decision: default deny by registered pattern. Rejected alternatives: a path-prefix allow-list plus an "everything outside `/api/` passes" rule (a route outside `/api/` would pass unauthenticated) and per-handler checks (one forgotten handler is an open door). A test builds the node's real routes (with the user-service routes, the tracing control and the WebSocket upgrade) and the dashboard router and requires every declared route to be public or to answer 401 without a token.

- **Middleware**: Validates `Authorization: Bearer <token>` (or, for browsers, the `plexspaces_token` session cookie), extracts claims, stamps the identity headers from them and sets the claims in request extensions. Downstream handlers use tenant_id from JWT only (not from path or client headers when auth is on).
- **Observability**: On auth failure, the middleware logs without exposing tokens:
  - **503** (no JWT key configured): `warn` `Auth: JWT key not configured (returning 503)` with the `path` field
  - **401**: `debug` `Auth: JWT validation failed (401)` with the `path`, `has_bearer` and `has_cookie` fields (debug level because an unauthenticated caller controls its frequency)
- **Credential size**: the `Authorization` header (or, for browsers, the `plexspaces_token` cookie value) may be at most 8 KB on HTTP and gRPC alike (`MAX_AUTHORIZATION_BYTES`); larger values are rejected unparsed (`401`).
- **`GET /metrics`** is authenticated like `/api/*` and is **tenant-scoped**: with auth on it needs a bearer token (a user JWT or a long-lived API token) and returns only the series labelled with the caller's `tenant_id`, narrowed for a token whose grant lists namespaces to the series of those namespaces plus the tenant's user series (see "metrics visibility" under [Namespace authorization](#namespace-authorization)). The node-wide exposition mixes every tenant's series with node-level ones, so it is never served anonymously. There is no platform-operator role, so node-level series (process, topology, aggregate gRPC counters) are not reachable over HTTP with auth on; on a node with auth disabled the endpoint serves the whole registry. See [Metrics](metrics.md#scraping-with-authentication) for the Prometheus scrape configuration.
- **`GET /api/v1/nodes`** lists the cluster's nodes, which is infrastructure rather than tenant data (the registry is not tenant-filtered). The gRPC method is `SystemOnly`, and the bridge applies the same rule: with auth on it answers `403` to every user token, admin or not; on a node with auth disabled it lists the nodes.

#### HTTP status of a failed gRPC call

Every HTTP surface that turns a failed gRPC call into a response (the actor gateway `actor_call_failure`, every dashboard handler, the gRPC-Web rejection of the auth layer) uses ONE function, `plexspaces_grpc_middleware::http_status::http_status_of_code`, and one table, the grpc-gateway mapping, so a failure has the same status on every surface. The match is exhaustive over `tonic::Code`: a new code stops compiling instead of becoming a 500. The dashboard handlers that read a store directly (tenant list, actor stop) have no gRPC status to map; they answer 500 with the cause in the log only.

| gRPC code | HTTP status |
|-----------|-------------|
| `Ok` | 200 |
| `InvalidArgument`, `FailedPrecondition`, `OutOfRange` | 400 |
| `Unauthenticated` | 401 |
| `PermissionDenied` | 403 |
| `NotFound` | 404 |
| `AlreadyExists`, `Aborted` | 409 |
| `ResourceExhausted` | 429 |
| `Cancelled` | 499 |
| `Unknown`, `Internal`, `DataLoss` | 500 |
| `Unimplemented` | 501 |
| `Unavailable` | 503 |
| `DeadlineExceeded` | 504 |

The gRPC-Web rejection of the auth layer is the one narrowing: only `Unauthenticated` and `PermissionDenied` change the HTTP status (browsers surface those before the gRPC trailers); every other rejection stays HTTP 200 with the `grpc-status` header, which is what gRPC-Web clients read. Rejected alternatives: a table per handler (the tables would drift) and the full table for every code (a gRPC-Web client would see a transport error instead of the gRPC status for a malformed request).

Error enums carry proto codes (`ProcessGroupError::code()` -> `ProcessGroupErrorCode`, `BlobError::code()` -> `BlobErrorCode`), and a service derives its gRPC status from the code with one match, never from message text. Process groups reach HTTP through this table. Blob keeps its own code-to-status table because an oversized payload must be a 413, which this table would turn into a 429 (see [Error codes](detailed-design.md#error-codes)).

#### Browser access (CORS)

CORS applies to the whole single-port server (HTTP routes **and** gRPC-Web, the path browsers use for gRPC). By default no CORS headers are sent, so browsers allow only same-origin pages (the dashboard served by the node itself). To let another origin call the node, list it in the release config:

```yaml
runtime:
  grpc:
    cors_allowed_origins:
      - https://console.example.com
```

Only the listed origins are answered, with a fixed set of methods (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`) and request headers (`authorization`, `content-type`, `x-grpc-web`, `x-user-agent`, `grpc-timeout`, `x-namespace`, `x-accept-content-transfer-encoding`); `grpc-status`, `grpc-message` and `grpc-status-details-bin` are exposed to scripts. Credentials (cookies) are never allowed cross-origin. Each entry must be exactly what a browser sends in `Origin`: `http://` or `https://`, a host (name, IPv4 or bracketed IPv6) and an optional port, with no path (not even a trailing `/`), query, fragment or user info; `null` is refused. The single entry `"*"` allows any origin and is for local development only; it may not be combined with other entries. Any other entry stops the node from starting. Native gRPC clients are not subject to CORS.

The WebSocket upgrade (`/ws`) is not covered by CORS (a browser sends no preflight for it), so the node checks the `Origin` header itself, against the same `cors_allowed_origins` list and the same comparison. A request without `Origin` (the CLI, other nodes) is allowed. An `Origin` is allowed when it is in the list (or the list is `"*"`) or when its host and port equal the request's `Host` header **and that `Host` is one the node serves**: listed in `runtime.grpc.served_hosts` (`host[:port]`, compared whole and ignoring case, so a port must match; entries are validated at load: non-empty, no scheme, path, user info or whitespace), or a loopback `Host` (`localhost`, 127.0.0.0/8, `::1`, any port) while the node's listen address is itself loopback. An empty `served_hosts` therefore means loopback only. Rationale: under DNS rebinding the attacker page chooses both `Origin` and `Host` (`evil.example` for both), so their equality proves nothing; the operator names the hosts the node's own pages are reached under. Rejected: dropping the same-authority rule (it would break the dashboard and static apps the node serves, unless every one were listed as a CORS origin with its scheme), and trusting a loopback `Host` on any bind (a rebinding page reaches a public bind under a loopback name). Anything else, including `null`, is refused with 403 and the fixed body `{"error":"origin not allowed"}` (counted in `plexspaces_ws_upgrades_refused_total{reason="origin"}`). The check runs after authentication, so a caller without a valid token gets the 401 and learns nothing about the list; an empty list therefore refuses every foreign origin. The upgrade already refuses cookies and needs a bearer or query token: the origin check is defence in depth against a foreign page that obtained a token. A rebinding page also still needs the token.

#### Listener

The node binds one TCP listener with `SO_REUSEADDR` (fast restarts) and **without** `SO_REUSEPORT`: with that option any other process of the same user could bind the same port and receive a share of the connections, bearer tokens included. Running several nodes on one host needs different ports, as before.

#### Rate limiting

Failed authentication is limited per client address by the node (see [Failed-auth limiter](#failed-auth-limiter)); a flood of bad tokens costs a signature check each, bounded by the 8 KB credential cap. Authenticated request volume can be limited per tenant with `runtime.grpc.rate_limit` (a token bucket keyed by the verified tenant, inside the auth layer; peer-node calls and the public liveness check are exempt, see [Installation: gRPC server layers](installation.md#grpc-server-layers)); volume from anonymous callers and HTTP routes is not limited at the node: rate limit it at the load balancer or proxy.

### Deployed app pages (`/apps/`)

A tenant admin deploys the files under `/apps/{tenant_id}/{app_id}/`; the node serves them without credentials from the same origin as the dashboard and the API. Script in a deployed HTML or SVG file would therefore run with the node's origin and could call the API with a visitor's session cookie. Every `/apps/` response (including 404s and the redirect) carries `Content-Security-Policy: sandbox allow-scripts; frame-ancestors 'none'` (one `map_response` layer, `sandbox_headers`, on `static_apps_router`) so the page gets an opaque origin and cannot be framed: scripts run, but the page has no cookies, no storage of the node origin and its requests to the node are cross-origin. The layer also sets `X-Content-Type-Options: nosniff` so a file is not reinterpreted as another type, and `Referrer-Policy: no-referrer`. Test: `apps_responses_carry_the_sandbox_headers`.

The headers come from one helper, `plexspaces_common::response_headers::insert_hardening_headers`, which sets `nosniff` and `Referrer-Policy: no-referrer` and adds one of three policies unless the handler already set a `Content-Security-Policy` (a route-wide layer cannot weaken a stricter per-route policy). Rejected: a copy of the header list per serving crate (the lists drift).

| Response | Policy |
|----------|--------|
| `/apps/` pages (above) | `sandbox allow-scripts; frame-ancestors 'none'` |
| Blob downloads (REST and dashboard) | `sandbox` |
| Dashboard pages and API (`/api/v1/dashboard/*`) | `frame-ancestors 'none'; base-uri 'none'; object-src 'none'` |

The dashboard policy carries no script-source directive because the dashboard pages contain inline scripts.

Effect on apps: a page in the sandbox cannot use the session cookie and cannot read a cross-origin API response (the CORS list `runtime.grpc.cors_allowed_origins` refuses the `null` origin a sandboxed page sends). The example apps served from `/apps/` that call the node from the page are `examples/typescript/apps/ws_chat_room/static` and `examples/typescript/apps/mersenne_prime/static`: both open a WebSocket to `/ws` with a token typed into the page (`?token=`), which is neither a cookie nor a CORS request, so they keep working; they use no cookie or storage. No other example has a static page (`find examples -name '*.html'` lists only these two). A page that needs the cookie or to read an API response must wait for a separate origin for apps (tracked as a later item; `allow-same-origin` would defeat the sandbox and is not set). Rejected alternatives: per-application authentication (not built), serving `/apps/` from a separate origin now (needs deployment changes), and sanitizing uploaded HTML (cannot be made complete).

### gRPC authentication (node::grpc_auth)

The node's gRPC services (native gRPC and gRPC-Web) are protected by one layer, `node::grpc_auth`, applied with `GrpcHttpServerBuilder::wrap_grpc_routes` to **all** services. The `plexspaces-grpc-middleware` crate provides the building blocks (`JwtClaims::stamp_identity_headers`, `NodeTokenMinter`, the server builder). `grpc_auth` is the only gRPC authentication path; a client certificate under inbound mTLS only gates the connection and authenticates no call. The per-tenant rate limit (`runtime.grpc.rate_limit`) is applied inside this layer, after the verified identity is stamped, so a caller cannot choose its bucket; peer-node calls are exempt (see [Installation: gRPC server layers](installation.md#grpc-server-layers)).

#### Method policy table

`grpc_auth::policy_for` maps every gRPC method (exact `/package.Service/Method`) to who may call it; methods that are not listed are denied, and the node refuses to start if a registered service has no entry (`ensure_services_classified` over the server builder's service names, exercised by the `Node::start` integration tests). No test reads generated source: `every_classified_method_exists_on_the_real_server` starts a node and checks that every classified method of a registered service is routed, and unit tests send every classified path through the real layer as a member, a tenant admin, an internal node call and a delegated node call, checking both denials and the intended ALLOWs against a hand-written access class for EVERY method (kept apart from the policy table and required to cover exactly the classified paths), and again against an independent reading of each table row. What cannot be derived without the proto descriptor is the reverse direction (a new generated method that was never classified); it is denied at runtime by the default rule, so it fails closed rather than open.

| User access | Meaning |
|---|---|
| `Public` | no credentials (only `grpc.health.v1.Health/Check`) |
| `Member` | any authenticated user; the service scopes data to the token's tenant |
| `TenantAdmin` | a token with `is_admin`; acts in its own tenant only |
| `SystemOnly` | no user token. Reserved for the node-internal system scope; there is no platform-operator role yet, so these operations are not available remotely with auth on |

| Node access | Meaning |
|---|---|
| `Internal` | a peer acting for itself, in the system scope |
| `Delegated` | a peer forwarding work for a client, in the client's tenant |
| `InternalOrDelegated` / `None` | either kind / peers refused |

Highlights: the `NodeService` control plane (RegisterNodes, UnregisterNode, ConnectNodes, DisconnectNodes), `TracingControlService`, `SystemService` (shutdown, backup, config, logs, metrics; `Shutdown` takes no timeout or graceful flag, so a caller cannot override the operator's shutdown budget), `MetricsService` exports and `ServiceLinkService` writes are `SystemOnly`. The typed `Record*` RPCs (`RecordMessageRouting`, `RecordActorActivation`, `RecordChannelMetrics`) are `SystemOnly` with no node access either: they write the framework's own `plexspaces_*` series, which dashboards and alerts trust, so no remote caller (tenant or peer node) may forge them; the node records those series in process. `MetricsService.GetMetrics` is `SystemOnly` for users and `InternalOrDelegated` for peers: an `internal` node call sees every series, a delegated call (a peer forwarding a tenant's dashboard query) is answered with that tenant's series only (it carries the wildcard grant, so every namespace of the tenant; the forwarding dashboard filters the rows), and a request without the layer's marker is `Unauthenticated`. `MetricsService.RecordMetric` is `Member`: the handler exports every series under the caller's `tenant_id` and caps them (128 per tenant, 1024 per node), so tenants cannot overwrite each other or exhaust the registry. `UserService.UpdateUser` is `Member` because the handler allows an admin of the user's tenant or the account owner (who cannot grant admin to themselves); making it `TenantAdmin` would have made the owner path unreachable. `UserService.SetUserGrants` (roles, groups, allowed namespaces) is `TenantAdmin`, so an account owner cannot grant itself privileges. `UserService.GetOrCreateByEmail` stays `SystemOnly` with no node access: account provisioning is not a network operation (the OIDC login flow calls the user repository in process), so no remote caller reaches it. `SchedulingService` capacity reads (`GetNodeCapacity`, `ListNodeCapacities`: cluster topology, read in the system scope) are `SystemOnly` for users and `Internal` for peer nodes (so a peer acting for itself can read them and no tenant, admin or delegated call can), and the handler grants the system scope only on the layer's `AuthenticatedNodeCall` proof of an `internal` node call; a missing tenant header proves nothing, so any other request, including every request to a node without authentication (where no layer vouches for anyone), gets `PERMISSION_DENIED`. `NodeService`'s `ListConnectedNodes` is `SystemOnly` as well, and so is its HTTP bridge `GET /api/v1/nodes` (see above). The dashboard's `GetDashboardMetrics` and `GetMetricsTable` are `Member` but tenant-scoped: a tenant sees only the series labelled with its `tenant_id` (a `tenant_id` label filter it supplies is replaced by its own) and, for a token whose grant lists namespaces, only those namespaces' series plus the tenant's user series; only a node without authentication returns the whole recorder. Every method of `FirecrackerVmService` (`CreateVm`, `BootVm`, `PauseVm`, `ResumeVm`, `StopVm`, `GetVmState`, `ListVms`, `DeployApplication`, `UndeployApplication`) is `SystemOnly` with no node access, i.e. denied to every caller: the node neither builds nor registers that service, and starting host processes and TAP devices needs a platform-operator role that does not exist, so a future registration cannot ship open. A test reads the RPC names from the proto and fails if one has no deny row or a row outlives its method. The host side of Firecracker is hardened independently of this table: VM ids are validated (`^[A-Za-z0-9_-]{1,64}$`), all files live in a 0700 per-node runtime directory and are only deleted after proving they are inside it, and kernel, rootfs and boot arguments are never taken from a request (see the [Firecracker crate](../crates/firecracker/README.md#host-safety-phase-0)). `WasmRuntimeService.DeployModule` (the service's only RPC), `ApplicationDeployService.DeployApplication`, `ApplicationService.UndeployApplication`, `UserService` admin RPCs and `ObjectRegistry` writes are `TenantAdmin`. Registering an object of type NODE is additionally refused to tenants. `Health/Watch` needs authentication; the health service caps open watchers at 64 per node and 8 per tenant (`MAX_HEALTH_WATCHERS`, `MAX_HEALTH_WATCHERS_PER_TENANT`), so one tenant cannot hold every slot.

#### Request size

The layer caps every request message at the method's `max_request_bytes` (5 MiB, module-sized for the two admin-only module methods, each the only method of its own service: `ApplicationDeployService`, `WasmRuntimeService`) before the caller is admitted, so an unauthenticated caller makes the node buffer at most one message of that size at a time. The cap is per gRPC message, not per call: native gRPC is read frame by frame (the 5-byte message header names the length) and a message declaring more than the limit ends the call with `RESOURCE_EXHAUSTED` ("request too large", fixed text) before its payload is read, so a client-streaming or bidirectional call may send any number of messages that each fit. gRPC-Web has no client streaming and is capped as one body (the base64 text flavour at `ceil(limit * 4 / 3) + 4`). A body error that is not the limit (client reset, protocol error) keeps its own status. Rejected alternative: exempting streaming methods, because nothing would then bound what an unauthenticated caller buffers before admission. See [Architecture: Large modules over gRPC](architecture.md).

#### Stream lifetime

A token is checked when a call opens, and a server stream can run for much longer. The auth layer therefore ends every streaming response it authenticated at the token's `exp`: a timer per stream (tokio time, the node's injected `Clock` for the wall-clock expiry; no polling) drops the handler's stream and the client sees the RPC finish with `UNAUTHENTICATED` (HTTP trailers on native gRPC, a trailer frame on gRPC-Web; the base64 gRPC-Web text variant just ends). The streaming methods are listed in `STREAMING_METHODS` (`Health/Watch`, `ActorService/StreamMessages`, `NodeService/StreamConnectedNodes`, `PoolService/StreamMetrics`, `BlobService/DownloadBlob`; the same list feeds the stream message counters); a method added later that streams must be added there (a test compares the list with the classified streaming methods of the proto descriptors). An expiry further than 30 years away is capped at 30 years so a huge `exp` cannot overflow the timer. Unary responses are not wrapped (it would cost a timer and a body adapter per call, and their handler has finished before the response reaches the layer), but every call, unary or streaming, is refused with `UNAUTHENTICATED` when its credential is already expired on the node's clock. Revocation is not pushed to an open stream: a revoked token's stream ends at its `exp` at the latest. WebSocket sessions on the HTTP side have their own cutoff at `exp` plus a periodic revocation recheck (see the WebSocket upgrade section).

The in-flight request counter that the shutdown drain waits for and that feeds the queue depth readiness input is one layer around the whole router, outside the authentication layer (`node/in_flight_layer.rs`). It reads only the request path (to skip `SystemService.BeginShutdown`, which drains the node itself; `SystemService.Shutdown` starts the node shutdown in the background and is SystemOnly) and never an identity, header or body, adds no metric labels, and counts a request for as long as its handler runs, so an unauthenticated call that the auth layer refuses is counted for the instant it takes to refuse it. Streams are not counted (their handler has returned), so an open `Watch` never holds a shutdown. The readiness threshold (`queue_depth_threshold`, 10 000 concurrent requests by default) is the bound on how far concurrent callers can push the count; the evaluator publishes a crossing within about 5 s, and the probes read the live count. See [Detailed Design: In-flight requests and the drain](detailed-design.md#in-flight-requests-and-the-drain).

`Health/Check` and `Health/Watch` answer by service name: the empty name is the whole node (alive and ready), and the Kubernetes probe names are `liveness` (alive and not shutting down; it ignores the dependencies, so a database outage fails readiness but never gets the pod restarted), `readiness` (alive and ready through the cached dependency view; the same rule as the empty name) and `startup` (startup complete). All of them are `NOT_SERVING` once graceful shutdown began. Any other name is that service's own status (`UNKNOWN` when the node does not track it; `NOT_FOUND` is not used yet), and a service registered under one of the probe names is shadowed by the probe. The shipped manifests and compose files probe with `grpc_health_probe -service=startup|liveness|readiness`. A `Check` of `liveness` or `readiness` counts one probe of that kind in the probe counters, the empty name counts both, and `startup` counts none (there is no counter for it). `Health/Watch` is push-based: there is no polling. The health reporter publishes every status change on a `tokio::sync::watch` channel (`PlexSpacesHealthReporter::subscribe`, fed by lifecycle events and by the node's background evaluator, which re-runs the readiness checkers every `monitoring_interval`), and each `Watch` stream follows that channel: it sends the current status first, then only changes of the status of its own service name (the empty name is the whole node; a name the node does not track stays `UNKNOWN`). When the node begins shutting down every stream sends `NOT_SERVING` and then ends cleanly, so clients re-resolve instead of waiting on a node that is going away; the evaluator keeps running until that final status is published. A watcher that does not read a status within 30 s is dropped and frees its slot. `Watch` still needs authentication and stays capped (64 per node, 8 per tenant), and it does not count in the health probe counters (the evaluator counts its own runs as `source="background"`, `Check` as `source="probe"`). `Check` is unauthenticated, so it never runs dependency I/O per request: it reads the evaluator's cached results (re-run at most once per twice the evaluation interval, whatever the request rate), and each checker is bounded by a 5 s timeout. See [metrics](metrics.md#node-and-delivery) for the probe counters.

#### Trust model

| Caller | Proof | Identity the handler sees |
|---|---|---|
| End user | exactly one `Authorization: Bearer <JWT>` header (no session cookie on gRPC); signature, expiry, non-empty valid `tenant_id`, API-token revocation (fail closed, see below) | `x-tenant-id`, `x-user-id`, `x-admin`, `x-user-roles`, `x-user-groups` stamped from the claims; every client-sent value and `x-node-caller` removed |
| Peer node, `internal` call | node token + `x-plexspaces-call-kind: internal` | system scope (an `x-namespace` it carries must be a single valid namespace name, like for every other caller), only on methods whose policy grants `Internal`; granted by the `AuthenticatedNodeCall` request extension the layer inserts (`x-admin: true` and no tenant are also stamped for logs, but authorize nothing) |
| Peer node, `delegated` call | node token + `x-plexspaces-call-kind: delegated` | exactly one valid `x-tenant-id`, optional single valid `x-namespace` and single `x-user-id` (printable ASCII without whitespace, at most 256 bytes); **never admin** (`x-admin` removed); only on methods whose policy grants `Delegated` |
| Peer node, wrong or missing kind, or a method outside its kind | node token | rejected: `INVALID_ARGUMENT` (kind or tenant), `PERMISSION_DENIED` (method) |
| Anyone else | none, invalid, expired, foreign key, duplicated or oversized `authorization` | `UNAUTHENTICATED` (`UNAVAILABLE` if no JWT key) |

gRPC-Web callers additionally get HTTP 401 or 403. System scope is reachable only through an `internal` node call, and only on positive proof from the layer: `plexspaces_actor::AuthenticatedNodeCall` (node id and call kind) in the request extensions, which only `grpc_auth` inserts after validating a node token (extensions never cross the wire, and the layer removes any `AuthenticatedNodeCall` or `JwtClaims` it finds before authenticating). `request_context_from_grpc_request` and `request_context_from_grpc_metadata` never produce the system scope, whatever headers they see; only `request_context_from_grpc_call` (used by `NodeService`, the one service that serves internal node calls) does, when auth is enabled and the proof is present with kind `internal`. Forged `x-node-caller` / `x-admin` / `x-plexspaces-call-kind` headers without the proof yield no context at all (a tenant is required with auth on). Tenant and namespace names in tokens and delegated headers are validated (`plexspaces_common::validate_tenant_name`: at most 128 bytes, `[A-Za-z0-9._-]`, reserved names refused, also when tenants are created).

**Node token.** A JWT signed with the cluster JWT key (`NodeTokenMinter`): `iss=plexspaces-node`, `aud=plexspaces-node-mesh`, `sub=node:<node_id>`, a `node:` key id, `nbf`/`iat`/`exp`, lifetime **120 seconds**, cached and refreshed after half its life. `nbf` is backdated by `NODE_TOKEN_NBF_SKEW_SECS` (5 s) so a receiver whose clock trails the minter's by a fraction of a second does not reject a fresh token; `exp` is exact. Verification (`validate_node_token`) requires all of these, with **zero clock leeway** (clocks of cluster nodes must still be synchronised: a receiver more than 5 s behind rejects the token, and one ahead sees it expire on time), and user-token validation rejects the node issuer and audience, so neither kind of token is accepted in place of the other. The token is never logged or used as a metric label.

**Where the token is sent.** `GrpcConnectionManager` channels (`NodeChannel`) add the token to calls without their own `authorization` only when the connection is TLS, or the operator opted in to plaintext and the peer is a configured seed node. Otherwise the call fails (`UNAUTHENTICATED`), it is never sent unauthenticated or to an arbitrary address. The end user's token is never forwarded between nodes. With auth on, the node installs the token source (and refuses unsafe setups) in `Node::start`, before any outbound call.

**Authentication snapshot.** Whether authentication is enabled is decided once, in `Node::start`, after the release's security config has been registered (so the snapshot sees the final config), and frozen in the service locator (`ServiceLocatorImpl::freeze_auth_disabled`). From then on `is_auth_disabled()` returns that value for every consumer (the gRPC layer, the HTTP gateway, dashboard and handlers building request contexts); the `PLEXSPACES_DISABLE_AUTH` environment variable and later `register_security_config` calls are not consulted, so a handler can never treat a request as authenticated while the layer let it through unauthenticated, or the reverse. Freezing a different value a second time is an error. With authentication disabled the key is best effort, but a configured key that cannot be used (an unreadable file, a PEM with no private key) is logged as a structured warning (`configured JWT key is unusable; continuing because authentication is disabled`) and returned in `ResolvedAuth::key_error`; the node still starts. Nothing configured is not an error. Rejected alternative: failing startup, which would stop a development node over a key it does not use.

**API token revocation fails closed.** A token with a `jti` (an API token) is checked against the revocation list on every request, over gRPC and HTTP. If the lookup errors, the request is refused with `503` / `UNAVAILABLE` (never accepted); if the node started without a revocation list (user database unreachable at startup), every `jti` token is refused the same way until the node is restarted with the database, while session tokens (no `jti`) keep working. Lookups are cached for a short TTL (`RevocationCachingTokenRepository`: 5 s, 10 000 tokens, time from the injected `Clock`, errors never cached). A cached "revoked" is sticky: a "not revoked" answer from a lookup that started before a revocation and finished after it never replaces it. A revocation made through the node that serves the request is effective immediately; one made on another node or directly in the database is visible after at most the TTL. Counted in `plexspaces_auth_revocation_unavailable_total{cause}`.

**Blast radius.** The token proves the caller holds the cluster JWT key; protect that key like a root credential (anyone holding it can mint any user token). A captured node token, replayed within its 120 seconds (there is no per-call nonce), acts as a **non-admin member of any tenant, on the delegable methods only**; cross-tenant system scope is reachable only on the internal methods (membership pings, node metrics, application status). The call kinds and lists limit the damage of bugs and captured tokens; they are not a boundary against a compromised node.
**Observability.** `plexspaces_grpc_auth_rejections_total{reason}` (`auth_unavailable`, `unauthenticated`, `header_too_large`, `method_unlisted`, `user_class_denied`, `node_call_kind_invalid`, `node_method_denied`, `node_tenant_invalid`, `scope_name_invalid`, `namespace_denied`), `plexspaces_http_namespace_denials_total` (HTTP namespace refusals), `plexspaces_grpc_auth_accepted_total{caller="user|node"}`, `plexspaces_node_token_withheld_total` and `plexspaces_auth_token_rejections_total`. Rejections are logged at debug level (an unauthenticated caller controls their rate).

**`GetActorStates` limits.** A request may carry at most `MAX_ACTOR_STATES_PER_REQUEST` (1000) actor ids (above that: `INVALID_ARGUMENT`); malformed ids are skipped and counted in `plexspaces_actor_states_malformed_ids_total` instead of failing the batch, and lookups run with bounded concurrency. The client splits larger questions into batches, bounds each request with `ACTOR_STATES_REQUEST_TIMEOUT` and every new connection with `GRPC_CONNECT_TIMEOUT`.

**Clients.** The CLI sends the token in `PLEXSPACES_TOKEN` as a bearer token; `RemoteActorClient::with_bearer_token` does the same for Rust callers. Without a token a node with auth enabled answers `UNAUTHENTICATED`. The CLI dials `host:port` and `http://` addresses in plaintext and `https://` addresses over TLS, trusting only the CA file named by `PLEXSPACES_TLS_CA` (no system roots; without it an `https://` address is refused). It **refuses to send `PLEXSPACES_TOKEN` in plaintext to a non-loopback host** (anything but `localhost` and loopback IPs) unless `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true` is set, and gives up connecting after 10 seconds.

#### Generated certificates

`CertificateGenerator` (development and test clusters only) writes `ca.key` and `server.key` with mode `0600` set at creation, through a temporary file renamed into place, so a private key is never readable by other users, not even briefly, and a looser pre-existing file is replaced. The four files (CA certificate and key, server certificate and key) are replaced as a set: all are staged first, then the server certificate is removed, the others renamed into place and the server certificate renamed last, so a crash in between leaves a set that fails the "all four exist" check and is regenerated, never a CA that does not match the server certificate. Production certificates should come from cert-manager or Vault PKI.

#### gRPC tenant-id vs namespace (caller contract)

- **Tenant-id**: Callers do **not** choose tenant by setting metadata themselves when JWT auth is enabled. The JWT proves identity; middleware writes `x-tenant-id` (and related identity headers) from validated claims. Treat any pre-middleware client value as untrusted; the gRPC auth layer removes client-supplied identity headers and repopulates them from the verified claims.
- **Namespace**: `x-namespace` may be supplied for request scoping (or taken from proto fields / labels where documented). Services build `RequestContext` via `request_context_from_grpc_request` so tenant and namespace follow the same validation rules as HTTP.
- **Services**: gRPC handlers should use `request_context_from_grpc_request` (or equivalent) for every RPC that touches tenant-scoped state. Avoid ad hoc `RequestContext::new_without_auth("", "")` on code paths that perform routing or registry access.
- **WASM host routing**: When a WASM actor sends or asks, the host must derive `RequestContext` from the registered sender actor/runtime metadata instead of manufacturing an empty tenant. That preserves the tenant established by the verified JWT and the namespace already bound to the actor identity.

### RequestContext and Auth

- **Auth enabled**: `request_context_from_grpc_request` uses `auth_enabled = !service_locator.is_auth_disabled().await`. Tenant_id must be present in metadata (set by the auth layer from the verified JWT). If missing, errors include a hint: *"Authentication required: provide a valid JWT. For local testing, set PLEXSPACES_DISABLE_AUTH=1."*
- **Auth disabled**: Tenant_id may come from metadata or defaults for local testing.

## Environment Variables

### Security Variables

```bash
# Outbound node-to-node TLS paths (used when runtime.security.mtls.enable_mtls is true in the
# release config; a path set in the config wins over its variable)
PLEXSPACES_MTLS_CA_CERT=/certs/ca.crt
PLEXSPACES_MTLS_SERVER_CERT=/certs/server.crt
PLEXSPACES_MTLS_SERVER_KEY=/certs/server.key

# JWT (ES256 only; a persistent key is required when auth is enabled)
PLEXSPACES_JWT_PRIVATE_KEY=...          # Inline ES256 PEM (for Docker/K8s secrets)
PLEXSPACES_JWT_PRIVATE_KEY_FILE=...     # Path to ES256 PEM file (generated and saved if missing, only on a node without seed nodes)
# Not read by the node (no external issuer or JWKS validation, no configurable claim names):
#   PLEXSPACES_JWT_ISSUER, PLEXSPACES_JWT_JWKS_URL, PLEXSPACES_JWT_TENANT_ID_CLAIM

# CLI
PLEXSPACES_TOKEN=...                    # User token the CLI presents
PLEXSPACES_TLS_CA=/certs/ca.crt         # CA that signed the node certificate; required to dial https:// nodes
PLEXSPACES_ALLOW_PLAINTEXT_TOKEN=true   # Let the CLI send its token in plaintext to a non-loopback node (unsafe)

# Security
PLEXSPACES_DISABLE_AUTH=false  # Set to true to disable auth for testing (development only)
PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=false  # Needed to start with auth disabled on a non-loopback address
```

## Preventing Unauthorized Access

PlexSpaces uses a multi-layered security approach to prevent unauthorized access:

### 1. Node token over TLS: Preventing Node Impersonation

**Problem**: An attacker could impersonate a legitimate node in the cluster, or capture the credential nodes use.

**Solution**: Nodes authenticate to each other with the node token (verified with the cluster JWT key), and the token is sent only over TLS to CA-verified peers, or to configured seed nodes when plaintext is explicitly allowed.

**What it does not do**: the node does not verify client certificates on inbound connections, so TLS alone does not authenticate a caller; the node token does. Terminate TLS in a proxy or mesh if you also want transport-level client authentication.

**Prevents**:
- Calls from processes that do not hold the cluster JWT key
- Sending the node credential to an address an attacker chose (untrusted destinations get no token)

**Does not prevent**: a compromised node or a leaked cluster JWT key (both can mint tokens).

### 2. JWT: Verifying User Identity

**Problem**: An attacker could send requests without proper authentication.

**Solution**: JWT tokens verify user identity and extract tenant context.

```rust
// JWT middleware validates token and extracts tenant_id
let claims = jwt::decode(&token, &decoding_key, &validation)?;
let tenant_id = claims.claims.get("tenant_id")
    .ok_or(AuthError::MissingTenantId)?;
```

**How it works**:
- User authenticates with identity provider (OAuth2/OIDC)
- Identity provider issues JWT token with tenant_id claim
- PlexSpaces validates JWT signature and expiration
- Tenant_id extracted from claims and added to RequestContext
- Invalid tokens result in 401 Unauthorized

**Prevents**:
- ✅ Unauthenticated requests
- ✅ Token tampering (signature validation)
- ✅ Expired token reuse (expiration check)

### 3. RequestContext: Propagating Security Context

**Problem**: Tenant context could be lost or tampered with during request processing.

**Solution**: RequestContext carries tenant_id through the entire call chain.

```rust
// RequestContext created from JWT claims
let ctx = RequestContext::new(tenant_id)
    .with_user_id(user_id)
    .with_namespace(namespace);

// Context passed to all service/repository methods
let result = blob_service.upload_blob(&ctx, name, data).await?;
```

**How it works**:
- RequestContext created at API boundary (from JWT)
- Context is immutable and passed by reference
- All service methods require RequestContext
- Context cannot be modified mid-request
- Missing context results in compilation error (type safety)

**Prevents**:
- ✅ Tenant context loss
- ✅ Context tampering (immutable)
- ✅ Missing tenant_id (compile-time check)

### 4. Narrowed Queries: Database-Level Enforcement

**Problem**: An attacker could bypass application-level checks and access other tenants' data.

**Solution**: All SQL queries automatically filter by tenant_id and namespace.

```rust
// Repository method automatically filters by tenant_id
async fn get(&self, ctx: &RequestContext, blob_id: &str) -> Result<Option<BlobMetadata>> {
    // Query ALWAYS includes tenant_id and namespace filters
    sqlx::query("SELECT * FROM blob_metadata WHERE blob_id = $1 AND tenant_id = $2 AND namespace = $3")
        .bind(blob_id)
        .bind(ctx.tenant_id())  // From RequestContext
        .bind(ctx.namespace())  // From RequestContext
        .fetch_optional(&*self.pool)
        .await
}
```

**How it works**:
- All repository methods require RequestContext
- SQL queries ALWAYS include `WHERE tenant_id = $X AND namespace = $Y`
- Database enforces tenant boundaries (even if application code has bugs)
- No way to bypass tenant filtering (enforced at type level)

**Prevents**:
- ✅ Cross-tenant data access
- ✅ SQL injection attacks (parameterized queries)
- ✅ Bypassing application-level checks

### 5. Method policy and admin classes

**Problem**: Authenticated users should not reach operator or cross-tenant operations.

**Solution**: the gRPC policy table (`node::grpc_auth`) classifies every method. Operator operations are `SystemOnly` (no user token), code-deploying and tenant-administration operations are `TenantAdmin` (token with `is_admin`, acting in its own tenant), everything else is `Member` and relies on the service's tenant scoping. The HTTP routes of the node's main router follow the same table through the shared gate (`http_routes/policy_gate.rs`, `authorize_caller`), and the blob REST routes authenticate in `blob_http_router::authenticate` (all `Member` rows). Role names in tokens are carried for handlers but are not an authorization input of the layer.

**Prevents**:
- A tenant user changing which nodes the node talks to, reading node-wide configuration or shutting the node down
- Privilege escalation through a delegated node call (delegated calls are never admin)

### 6. Complete Security Flow

Here's how all layers work together to prevent unauthorized access:

```
1. User Request
   ↓
2. Transport (node-to-node)
   - TLS to a CA-verified peer (or a configured seed with the plaintext opt-in)
   - Node token attached by the connection manager
   ↓
3. JWT Validation (if user API)
   - Validates token signature
   - Checks expiration
   - Extracts tenant_id, user_id, roles
   ↓
4. RequestContext Creation
   - tenant_id from JWT (required)
   - user_id from JWT (optional)
   - roles from JWT (optional)
   - request_id generated (ULID)
   ↓
5. Service Layer
   - Validates RequestContext
   - Checks roles (if needed)
   - Passes context to repository
   ↓
6. Repository Layer
   - All queries filter by tenant_id
   - Database enforces boundaries
   - Returns only tenant's data
   ↓
7. Response
   - Data scoped to tenant
   - Audit log includes tenant_id
```

### Security Guarantees

With all layers in place, PlexSpaces guarantees:

1. **No Unauthenticated Access**: All requests require a valid JWT (user APIs) or node token (node-to-node) when auth is enabled
2. **No Cross-Tenant Access**: Database queries always filter by tenant_id
3. **No Context Tampering**: RequestContext is immutable and type-checked
4. **No Privilege Escalation**: every gRPC method has an access class; delegated node calls are never admin
5. **No SQL Injection**: All queries use parameterized statements
6. **Audit Trail**: All operations log tenant_id for compliance

### Example: Unauthorized Access Attempt

Let's trace what happens when an attacker tries to access another tenant's data:

```rust
// Attacker sends request with tenant-1 JWT
let attacker_ctx = RequestContext::new("tenant-1".to_string());

// Attacker tries to access tenant-2's blob
let blob_id = "blob-123";  // Belongs to tenant-2

// Repository query automatically filters by tenant_id
let result = repository.get(&attacker_ctx, blob_id).await?;
// SQL: SELECT * FROM blob_metadata 
//      WHERE blob_id = 'blob-123' 
//      AND tenant_id = 'tenant-1'  ← From RequestContext
//      AND namespace = 'default'
// Result: None (blob belongs to tenant-2, not tenant-1)

// Attacker gets NotFound error, not tenant-2's data
assert!(result.is_none());
```

**What prevented the attack**:
- ✅ JWT validation ensured attacker can only use tenant-1 context
- ✅ RequestContext carried tenant-1 (immutable)
- ✅ SQL query filtered by tenant-1 (database-level enforcement)
- ✅ No way to bypass tenant filtering (type-safe)

## Auth Headers & Security Schemes (OpenAPI-Style)

### Overview

PlexSpaces supports propagating authentication credentials and custom headers through the
entire call chain via the `RequestContext.headers` field. This follows the same patterns
defined by [OpenAPI 3.0 Security Schemes](https://swagger.io/docs/specification/authentication/),
allowing actors and services to make authenticated outbound calls using credentials
propagated from the original request.

### Supported Security Schemes

PlexSpaces maps to OpenAPI security scheme types:

| OpenAPI Scheme                     | PlexSpaces API                          | Header Key           | Example Value                 |
|------------------------------------|-----------------------------------------|----------------------|-------------------------------|
| `type: http, scheme: bearer`       | `ctx.with_bearer_token(token)`          | `authorization`      | `Bearer eyJhbGci...`         |
| `type: apiKey, in: header`         | `ctx.with_api_key_header(name, key)`    | `x-api-key` (or custom) | `sk-abc123`              |
| `type: apiKey, in: query`          | `ctx.with_api_key_query(name, key)`     | `apikey-query:<name>` | `sk-abc123`                  |
| `type: mutualTLS`                  | mTLS at transport layer                 | (TLS, not header)    | Certificate-based             |
| Custom headers                     | `ctx.with_header(name, value)`          | any lowercase name   | any value                     |

### OpenAPI Security Definitions (Proto-Generated)

Security schemes are defined in proto files using `protoc-gen-openapiv2` annotations and
are automatically included in the generated OpenAPI spec. From `common.proto`:

```protobuf
option (grpc.gateway.protoc_gen_openapiv2.options.openapiv2_swagger) = {
  // ...
  security_definitions: {
    security: {
      key: "BearerAuth";
      value: {
        type: TYPE_API_KEY;
        in: IN_HEADER;
        name: "Authorization";
        description: "JWT Bearer token. Format: Bearer <token>.";
      };
    };
  };
  security: {
    security_requirement: {
      key: "BearerAuth";
      value: {};
    };
  };
};
```

This generates the standard OpenAPI `securityDefinitions` / `security` blocks when
`protoc-gen-openapiv2` runs. The generated spec (`docs/openapi.json`) will include:

```json
{
  "securityDefinitions": {
    "BearerAuth": { "type": "apiKey", "name": "Authorization", "in": "header" }
  },
  "security": [{ "BearerAuth": [] }]
}
```

The node's own API accepts only the signed Bearer JWT. The `apiKey` rows in the table above
describe credentials the node forwards to external HTTP services through service links; the node
itself never accepts a static API key (the protos have no API-key messages or OpenAPI
schemes).

### Rust API

#### Attaching Credentials

```rust
use plexspaces_common::{RequestContext, RequestContextExt};

// Bearer token (most common — JWT)
let ctx = RequestContext::new("tenant-123".to_string(), "prod".to_string(), true)?
    .with_bearer_token("eyJhbGciOiJFUzI1NiIs...".to_string());

// API key in header
let ctx = RequestContext::new("tenant-123".to_string(), "prod".to_string(), false)?
    .with_api_key_header("x-api-key".to_string(), "sk-live-abc123".to_string());

// API key in query parameter
let ctx = RequestContext::new("tenant-123".to_string(), "prod".to_string(), false)?
    .with_api_key_query("api_key".to_string(), "sk-live-abc123".to_string());

// Multiple credentials + custom headers
let ctx = RequestContext::new("tenant-123".to_string(), "prod".to_string(), true)?
    .with_bearer_token("eyJ...".to_string())
    .with_header("x-request-source".to_string(), "mobile-app".to_string())
    .with_header("x-idempotency-key".to_string(), "req-abc-123".to_string());

// Bulk headers (e.g., from inbound HTTP request)
let mut headers = std::collections::HashMap::new();
headers.insert("authorization".to_string(), "Bearer eyJ...".to_string());
headers.insert("x-api-key".to_string(), "sk-abc".to_string());
let ctx = RequestContext::new("tenant-123".to_string(), "prod".to_string(), false)?
    .with_headers(headers);
```

#### Reading Credentials

```rust
// Bearer token (strips "Bearer " prefix)
if let Some(token) = ctx.bearer_token() {
    // token = "eyJhbGciOiJFUzI1NiIs..."
}

// Any header by name
if let Some(api_key) = ctx.get_header("x-api-key") {
    // api_key = "sk-live-abc123"
}

// API key query parameter
if let Some(key) = ctx.api_key_query("api_key") {
    // key = "sk-live-abc123"
}

// All HTTP headers (excludes internal apikey-query:* entries)
let http_headers = ctx.http_headers();
// Returns: {"authorization": "Bearer ...", "x-api-key": "sk-..."}

// All query-param API keys
let query_params = ctx.api_key_query_params();
// Returns: {"api_key": "sk-..."}
```

#### Creating Context from Auth with Headers

```rust
// From the validated identity (a proto skeleton) + inbound request headers
let skeleton = RequestContext {
    tenant_id: "tenant-123".to_string(),            // from JWT
    namespace: "prod".to_string(),                  // from request path
    user_id: "user-456".to_string(),                // from JWT sub
    admin: false,                                   // from JWT
    allowed_namespaces: vec!["prod".to_string()],   // from the JWT `namespaces` claim
    headers: inbound_headers,                       // propagate from request
    ..Default::default()
};
let ctx = RequestContext::from_auth(skeleton, /* auth_enabled */ true, /* default_tenant_id */ None)?;

// Work in another namespace of the same caller: authorized, grant kept
let ctx_b = ctx.derive_in_namespace("staging")?;   // NamespaceNotAllowed if "prod" is the only grant
```

### Proto Wire Format

The `RequestContext` proto message includes a `headers` map (field 11) and the caller's namespace grant (`allowed_namespaces`, field 12):

```protobuf
message RequestContext {
  string tenant_id = 1;
  string namespace = 2;
  string user_id = 3;
  string request_id = 4;
  string correlation_id = 5;
  google.protobuf.Timestamp timestamp = 6;
  map<string, string> metadata = 7;
  bool admin = 8;
  bool internal = 9;
  bool auth_enabled = 10;
  map<string, string> headers = 11;  // Auth/credential propagation
  repeated string allowed_namespaces = 12;  // Verified grant; see Namespace authorization
}
```

Headers survive proto serialization roundtrips:

```rust
let original = RequestContext::new_without_auth("t1".into(), "ns".into())
    .with_bearer_token("tok".to_string());

use prost::Message;
let restored = RequestContext::decode(original.encode_to_vec().as_slice()).unwrap();

assert_eq!(restored.bearer_token(), Some("tok"));
```

### WIT (WASM Actors)

The WIT `context` record includes a `headers` field for WASM actors:

```wit
record context {
    tenant-id: string,
    namespace: string,
    headers: list<tuple<string, string>>,
}
```

The host does not take the tenant, namespace or headers of a call from the record a guest passes: it acts under the context of the deployed application (`RequestContext::deployed_code`, see "Namespaces confine API callers and deployed code"), which carries no caller credentials. A guest sends outbound HTTP only through a named service link, with headers of its own choosing:

```python
# Python SDK example
from plexspaces import host

response = host.http_fetch("weather-api", "GET", "/v1/forecast?city=sf",
                           headers={"accept": "application/json"})
```

### Header Propagation Flow

```
Client Request
    │
    ├── Authorization: Bearer <JWT>
    ├── X-API-Key: sk-abc123
    └── X-Custom: value
         │
         ▼
┌────────────────────────────────┐
│   HTTP Gateway / gRPC Middleware│
│                                │
│  1. Validate JWT / node token  │
│  2. Extract tenant_id from JWT │
│  3. Build RequestContext with   │
│     headers from request       │
└────────────────────────────────┘
         │
         ▼
┌────────────────────────────────┐
│       RequestContext            │
│  tenant_id: "tenant-123"       │
│  namespace: "prod"             │
│  headers:                      │
│    authorization: Bearer <JWT> │
│    x-api-key: sk-abc123        │
│    x-custom: value             │
└────────────────────────────────┘
         │
    ┌────┴────┐
    ▼         ▼
 Actor     Service
  │           │
  │  ctx.bearer_token()
  │  ctx.get_header("x-api-key")
  │           │
  ▼           ▼
 Outbound HTTP/gRPC calls
 with propagated headers
```

### Security Considerations

1. **Bearer tokens from JWT only (when auth enabled)**: When authentication is enabled,
   the `authorization` header in `RequestContext.headers` is set from the validated JWT
   token only. Client-supplied `Authorization` headers are stripped by the auth middleware
   before being added to the context. This prevents token injection attacks.

2. **Header names are lowercase**: All header names are stored in lowercase per HTTP/2
   convention. The `with_header()` and `get_header()` methods handle case normalization.

3. **Sensitive headers should not be logged**: When logging `RequestContext`, the `headers`
   field may contain secrets (tokens, API keys). Use the `SecretMasker` utility or exclude
   headers from log output.

4. **Headers propagate across nodes**: When an actor message is forwarded to a remote node,
   `RequestContext` (including headers) is serialized via proto. Ensure auth headers are
   appropriate for cross-node propagation (e.g., internal service tokens vs. user tokens).

5. **API keys in query params are less secure**: The `with_api_key_query()` method stores
   keys internally but they may appear in URLs/logs. Prefer header-based API keys when
   possible.

6. **WASM actor sandbox**: a WASM actor acts under the deployed application's context, which
   carries no caller headers, and cannot modify the context of its parent. Headers flow
   downward (caller → callee), never upward.

### Comparison with OpenAPI Security Schemes

| Feature                    | OpenAPI 3.0               | PlexSpaces RequestContext         |
|----------------------------|---------------------------|-----------------------------------|
| Bearer token (HTTP)        | `type: http, scheme: bearer` | `with_bearer_token()`          |
| API key in header          | `type: apiKey, in: header` | `with_api_key_header(name, key)` |
| API key in query           | `type: apiKey, in: query`  | `with_api_key_query(name, key)`  |
| Mutual TLS                 | `type: mutualTLS`          | Transport-level mTLS config       |
| OAuth2 / OpenID Connect    | `type: oauth2` / `openIdConnect` | JWT token from OIDC provider → `with_bearer_token()` |
| Custom scheme              | extension (`x-*`)          | `with_header(name, value)`        |
| Multiple schemes (AND)     | `security: [{A, B}]`      | Chain multiple `with_*` calls     |
| Multiple schemes (OR)      | `security: [{A}, {B}]`    | Different code paths per scheme   |
| Scope-based authorization  | `security: [{A: [read]}]` | Roles/scopes in JWT claims        |

## Troubleshooting

### Common Issues

1. **HTTP 401 Unauthorized when calling `/api/v1/actors/...`**
   - **Cause**: Auth is enabled but no valid JWT was provided (or token is expired/invalid).
   - **Solution**: Send `Authorization: Bearer <token>` with a token created via `plexspaces jwt-create` (see [Creating JWT Tokens (CLI)](#creating-jwt-tokens-cli)). Or for local testing only: `export PLEXSPACES_DISABLE_AUTH=1` and restart the node.

2. **HTTP 503 when calling `/api/v1/actors/...`**
   - **Cause**: Auth is enabled but no JWT key is configured.
   - **Solution**: Set `PLEXSPACES_JWT_PRIVATE_KEY_FILE` (or `PLEXSPACES_JWT_PRIVATE_KEY`). Or for local testing: `export PLEXSPACES_DISABLE_AUTH=1`.

3. **"Missing required tenant_id in RequestContext"**
   - **Cause**: Auth is enabled but tenant_id was not set (e.g. JWT missing `tenant_id` claim or gRPC metadata not set by middleware).
   - **Solution**: Ensure JWT includes a non-empty `tenant_id` claim; ensure gRPC requests go through auth middleware so metadata is set. Error message includes: *"For local testing, set PLEXSPACES_DISABLE_AUTH=1."*

4. **"HS256 is not supported" / `PLEXSPACES_JWT_SECRET` is rejected at startup**
   - **Solution**: Unset `PLEXSPACES_JWT_SECRET` and provide an ES256 key through `PLEXSPACES_JWT_PRIVATE_KEY_FILE` or `PLEXSPACES_JWT_PRIVATE_KEY`.

5. **"Metadata tenant_id does not match context tenant_id"**
   - **Solution**: Ensure metadata tenant_id matches RequestContext (tenant_id comes from the verified JWT only when auth is on).

6. **Certificate validation fails**
   - **Solution**: Check CA certificate is correct and not expired.

## References

- [RequestContext](../crates/common/src/request_context.rs) - RequestContext with auth header propagation (see `with_bearer_token()`, `with_api_key_header()`, `with_header()`)
- [Common Proto](../proto/plexspaces/v1/common/common.proto) - RequestContext proto definition with `headers` field (tag 11) and OpenAPI security definitions
- [Security Proto](../proto/plexspaces/v1/security/security.proto) - Security API proto with OpenAPI security schemes
- [User Proto](../proto/plexspaces/v1/security/user.proto) - User, Tenant, and ApiToken message definitions
- [WIT Types](../wit/plexspaces-actor/types.wit) - WIT `context` record with `headers: list<tuple<string, string>>`
- [HTTP JWT validation](../crates/node/src/http_jwt.rs) - HTTP gateway JWT validation
- [Auth Routes](../crates/node/src/http_routes/auth_routes.rs) - OAuth/OIDC login, API token CRUD, user/tenant listing
- [OIDC Implementation](../crates/services/src/user_service/oidc.rs) - OIDC discovery, login redirect, callback handling
- [API Token Repository](../crates/services/src/user_service/api_token_repository.rs) - Token storage, validation, revocation
- [Tenant Repository](../crates/services/src/user_service/tenant_repository.rs) - Tenant CRUD and upsert
- [gRPC auth layer and method policy](../crates/node/src/grpc_auth.rs) - JWT / node token validation and the policy table
- [Node tokens](../crates/grpc-middleware/src/node_token.rs) - minting and validation
- [Certificate generation helper](../crates/grpc-middleware/src/cert_gen.rs) - development certificates (not wired into inbound TLS)
- [Connection manager](../crates/actor/src/grpc_connection_manager.rs) - outbound TLS and node-token attachment rules
- [CLI jwt-create](../crates/cli/src/security.rs) - CLI helper to create JWT tokens
- [Dashboard: Tokens](../crates/dashboard/static/dashboard/tokens.html) - API token management UI
- [Dashboard: Users](../crates/dashboard/static/dashboard/users.html) - User/tenant listing UI
