# plexspaces-facet - Dynamic Behavior Composition

**Purpose**: Runtime attachment of cross-cutting capabilities (durability, timers, key-value
access, locks, registry, process groups, ...) to actors without inheritance or recompilation.

See [Architecture](../../docs/architecture.md), [Detailed Design - Facets](../../docs/detailed-design.md#facets)
and [Getting Started](../../docs/getting-started.md).

## Key Components

| Item | File | Role |
|------|------|------|
| `Facet`, `InterceptResult`, `BeforeInterceptOutcome`, `ErrorHandling`, `FacetError`, `FacetMetadata` | `src/facet.rs` | The facet trait and the value types it exchanges with the container |
| `FacetContainer` | `src/facet_container.rs` | Per-actor container: priority ordering (higher first), lifecycle hooks, `intercept_before` / `intercept_after` |
| `FacetRegistry`, `FacetFactory` | `src/facet_registry.rs` | Create facets by type name from declarative config |
| `ExitReason` | `src/exit_reason.rs` | Facet-side view of the actor's exit reasons (`plexspaces-actor` provides the `From` conversion) |
| `LoggingFacet`, `MetricsFacet` | `src/*_facet.rs` | Built-in facets |
| `FacetManager` | `src/facet_manager.rs` | Actor-id keyed storage of containers |
| `capabilities::{keyvalue, locks, registry, process_groups, http_client}` | `src/capabilities/` | Capability facets that short-circuit well-known method names |
| `capabilities::http_client::HttpClientFacet` | `src/capabilities/http_client.rs` | Tenant-scoped outbound HTTP through the node's service links (`request(link, req)`); see [Detailed Design - HttpClientFacet](../../docs/detailed-design.md#httpclientfacet) |
| `EventEmitterFacet`, `VirtualActorLifecycleFacet`, `facet_helpers` | `src/` | Event fan-out (`EventEmitterFacet` publishes typed `ActorEvent`s on the node event bus topic `actor-events`), lifecycle trait for virtual actors, proto config helpers |

### Tenant scope

`FacetContainer::attach_with_tenant_context` injects the owning actor's `_tenant_id` and
`_namespace` into the config passed to `Facet::on_attach`. Capability facets (`LockFacet`,
`ProcessGroupFacet`, `RegistryFacet`, `KeyValueFacet`) use them to scope backend calls.
All four reject attachment unless `_tenant_id` is present and non-empty and `_namespace` is
present (the empty namespace is allowed); there is no defaulting to an empty tenant.

### Key-value backends

`KeyValueFacet::new` uses an in-memory store and returns an error for a malformed config or an
unknown `store_type` (it never silently falls back to defaults). For a durable backend build the store from
`plexspaces-keyvalue` and pass it in, for example a `plexspaces_keyvalue::ddb::DynamoDBKVStore`
(feature `ddb-backend` of that crate):

```rust,ignore
let facet = KeyValueFacet::with_store(Arc::new(dynamo_store), serde_json::json!({}), KEYVALUE_FACET_DEFAULT_PRIORITY)?;
```

### Facet config

`create_facets_from_config` reads only the keyed form `{"<facet_type>": {...}}`; each type must
be registered in the `FacetRegistry`. Entries that cannot be created are logged at error level
and skipped. The old flat form (`{"idle_timeout": ...}`) is not recognised.

## Usage

```rust,ignore
use plexspaces_facet::{BeforeInterceptOutcome, FacetContainer, LoggingFacet};

let mut container = FacetContainer::new();
container
    .attach_with_tenant_context(
        Box::new(LoggingFacet::new(serde_json::json!({"level": "DEBUG"}), 900)),
        "actor-id",
        Some("tenant".into()),
        Some("namespace".into()),
    )
    .await?;

match container.intercept_before("method", b"args", &headers).await? {
    BeforeInterceptOutcome::CallActor => { /* deliver the original args */ }
    BeforeInterceptOutcome::CallActorWithArgs(args) => { /* deliver replaced args */ }
    BeforeInterceptOutcome::ShortCircuit(reply) => { /* a facet answered */ }
    BeforeInterceptOutcome::Reject { facet, rejection } => { /* a facet refused (code + message) */ }
}
```

In application code attach facets through the actor / node APIs (SDK `spawn_with_facets`)
rather than building containers by hand.

## Metrics

All metrics are low cardinality: label values come from fixed enums, from the (small, fixed)
set of facet types, or from the tenant/namespace of the attached actor. Method names, group
names and object ids are never labels, and no per-call duration histograms are recorded.

| Metric | Type | Labels | Cardinality bound |
|--------|------|--------|-------------------|
| `plexspaces_facet_attach_total` | counter | `facet_type`, `outcome` (`ok`, `already_attached`, `failed`) | facet types x 3 |
| `plexspaces_facet_detach_total` | counter | `facet_type`, `outcome` (`ok`, `not_found`, `failed`) | (facet types + `unknown`) x 3 |
| `plexspaces_facet_active_total` | gauge | `facet_type` | facet types |
| `plexspaces_facet_intercept_total` | counter | `phase` (`before`, `after`), `outcome` (`continue`, `short_circuit`, `reject`, `error`) | 8 |
| `plexspaces_facet_locks_operations_total` | counter | `operation` (5 lock ops), `outcome` (`ok`, `error`), `tenant_id`, `namespace` | 10 x tenants x namespaces |
| `plexspaces_facet_process_groups_operations_total` | counter | `operation` (7 ops), `outcome`, `tenant_id`, `namespace` | 14 x tenants x namespaces |
| `plexspaces_facet_registry_operations_total` | counter | `operation` (4 ops), `outcome`, `tenant_id`, `namespace` | 8 x tenants x namespaces |
| `plexspaces_facet_metrics_calls_total` / `plexspaces_facet_metrics_errors_total` | counter | none | 1 each |

The interception path allocates nothing: with no facets attached it returns before touching
any lock or metric, and when no facet replaces the arguments or result the caller's bytes are
borrowed (`CallActor`, `Cow::Borrowed`) rather than copied. `detach` of an unregistered facet
is recorded as `facet_type="unknown"` so callers cannot mint series.

## Dependencies

`plexspaces-proto`, `plexspaces-common` (`RequestContext`, `KeyValueStore`), `plexspaces-keyvalue`
(lock managers), plus `tokio`, `async-trait`, `serde`, `serde_json`, `tracing`, `metrics`,
`thiserror`. Dependents: `plexspaces-actor`, `plexspaces-journaling`, `plexspaces-node`.

## Tests

Unit tests live next to the code (`cargo test -p plexspaces-facet --lib`); integration tests
that need a running node live in `crates/node/tests/suite/`.
