# plexspaces-facet - Dynamic Behavior Composition

**Purpose**: Runtime attachment of cross-cutting capabilities (durability, timers, key-value
access, locks, registry, process groups, ...) to actors without inheritance or recompilation.

See [Architecture](../../docs/architecture.md), [Detailed Design - Facets](../../docs/detailed-design.md#facets)
and [Getting Started](../../docs/getting-started.md).

## Facets in one picture

```mermaid
flowchart LR
    M[message] --> B[before_method<br/>high priority first]
    B -->|CallActor| A[actor handler]
    B -->|ShortCircuit / Reject| R[reply without the actor]
    A --> F[after_method<br/>low priority first]
    F --> OUT[reply]
```

A facet can pass, replace args or result, answer for the actor (cache hit, capability call) or
refuse. Terms: [concepts](../../docs/concepts.md); actor wiring: [actor system](../../docs/actor-system.md).

## Key components

| Item | File | Role |
|------|------|------|
| `Facet`, `InterceptResult`, `BeforeInterceptOutcome`, `ErrorHandling`, `FacetError` | `src/facet.rs` | The trait and the values it exchanges with the container |
| `FacetContainer` | `src/facet_container.rs` | Per-actor, priority-ordered, lifecycle hooks and interception |
| `FacetRegistry`, `FacetFactory` | `src/facet_registry.rs` | Create facets by type name from config |
| `FacetManager` | `src/facet_manager.rs` | Containers keyed by actor id |
| `ExitReason` | `src/exit_reason.rs` | Exit reason shared with the actor crate |
| `LoggingFacet`, `MetricsFacet`, `EventEmitterFacet` | `src/` | Built-in facets |
| `capabilities::*` | `src/capabilities/` | I/O facets: key-value, locks, registry, process groups, blob, HTTP client, secrets, streaming, transaction, stateless worker |
| `facet_helpers` | `src/facet_helpers.rs` | Read facet config from proto and keyed JSON |

## Priorities

Higher runs first before the actor and last after it. Each facet exports a
`*_FACET_DEFAULT_PRIORITY` constant; override with a `priority` key in its config.

Default values for every facet are listed in [actor-system: Facets](../../docs/actor-system.md#7-facets). The facets that live in `plexspaces-journaling` (virtual_actor, schema_validation, durability, execution_trace, timer, reminder) export their constants from that crate; everything else comes from this one.

### Scope and config

- `attach_with_tenant_context` injects `_tenant_id` and `_namespace` into `Facet::on_attach`
  config. Capability facets (locks, process groups, registry, key-value) refuse to attach without
  a non-empty tenant (an empty namespace is allowed); there is no default tenant.
- `KeyValueFacet::new` is in-memory and errors on a malformed config or unknown `store_type`.
  For durable storage build a store from `plexspaces-keyvalue` and use `KeyValueFacet::with_store`.
- `create_facets_from_config` takes only `{"<facet_type>": {...}}`. Types must be registered in
  the `FacetRegistry`; a facet that fails to build is logged and skipped.

## Usage

```rust,ignore
let mut container = FacetContainer::new();
container.attach_with_tenant_context(
    Box::new(LoggingFacet::new(serde_json::json!({"level": "DEBUG"}), 900)),
    "actor-id", Some("tenant".into()), Some("namespace".into()),
).await?;
match container.intercept_before("method", b"args", &headers).await? {
    BeforeInterceptOutcome::CallActor => {}
    BeforeInterceptOutcome::CallActorWithArgs(_args) => {}
    BeforeInterceptOutcome::ShortCircuit(_reply) => {}
    BeforeInterceptOutcome::Reject { .. } => {}
}
```

In application code attach facets with the SDK (`spawn_with_facets`), not by hand.

## Metrics

Low cardinality only: labels come from fixed enums, facet types, or the actor's tenant and
namespace; method names and object ids are never labels.

| Metric | Labels |
|--------|--------|
| `plexspaces_facet_attach_total` / `_detach_total` | `facet_type`, `outcome` |
| `plexspaces_facet_active_total` (gauge) | `facet_type` |
| `plexspaces_facet_intercept_total` | `phase`, `outcome` |
| `plexspaces_facet_{locks,process_groups,registry}_operations_total` | `operation`, `outcome`, `tenant_id`, `namespace` |
| `plexspaces_facet_metrics_{calls,errors}_total` | none |

With no facets attached, interception returns before touching any lock or metric, and
unmodified bytes are borrowed rather than copied.

## Dependencies

`plexspaces-proto`, `plexspaces-common` (`RequestContext`, `KeyValueStore`), `plexspaces-keyvalue`
(lock managers), plus `tokio`, `async-trait`, `serde`, `serde_json`, `tracing`, `metrics`,
`thiserror`. Dependents: `actor`, `application`, `dashboard`, `elastic-pool`, `journaling`, `node`, `service-traits`, `services`, `workflow`.

## Tests

Unit tests live next to the code (`cargo test -p plexspaces-facet --lib`); integration tests
that need a running node live in `crates/node/tests/suite/`.
