# plexspaces-common

Small shared building blocks that sit directly above `plexspaces-proto`. Most higher crates depend on it (22 of them), so anything two crates must agree on, such as a rule, a trait contract or an id helper, is defined once here instead of being copied. That also keeps the dependency graph free of cycles.

```mermaid
flowchart BT
  proto[plexspaces-proto] --> common[plexspaces-common]
  common --> upper["actor, services, channel, journaling, node, ..."]
```

See [architecture](../../docs/architecture.md) for the full layer map.

## What is in it

| Area | Modules | What they give you |
|------|---------|--------------------|
| Request identity | `request_context`, `request_context_ext`, `auth_layer`, `app_grant` | `RequestContext` plus `RequestContextExt`: tenant, namespace, auth flag, namespace grant, `new_without_auth`, `system_admin`, `deployed_code`. `AuthLayerApplied` proves a request passed the auth layer. `AppGrant` is what a deployed app may reach. |
| Names and ids | `scope_names`, `node_address`, `object_type`, `service_name_ext` | Tenant, namespace and app-id validation, reserved tenant names, the `x-allowed-namespaces` header, canonical node addresses and thin-node ids. |
| Configuration | `config_manager`, `release_config`, `metrics_config`, `storage_config`, `virtual_actor_config`, `activation_strategy` | `PLEXSPACES_*` env names and `initialize()`, the one place env overrides and defaults are applied to a `ReleaseSpec`. |
| Security | `security_validator`, `trusted_proxies`, `secrets`, `response_headers`, `content_disposition`, `grpc_content_type` | Startup validation of keys and mTLS files, trusted proxy parsing, read-only tenant-scoped secrets, hardening headers. |
| Service contracts | `channel_service`, `keyvalue_store`, `blob`, `outbox_service`, `task_service`, `elastic_pool`, `outbound_http` | Traits and typed errors. Implementations live in `channel`, `keyvalue`, `blob`, `elastic-pool` and `http-client`, so callers never depend on them directly. |
| Events | `event_bus`, `reachability` | Typed publish/subscribe over channel topics. Events are hints: consumers must re-read state. |
| Resilience and time | `retry`, `circuit_breaker`, `clock` | Backoff with jitter, a circuit breaker, and an injectable `Clock` (`ManualClock` lets tests move time instead of sleeping). |
| Paging and storage helpers | `paging`, `storage_encoding`, `stable_hash`, `app_storage`, `http_route` | Keyset paging with opaque tokens, tenant-safe key segments, a stable FNV-1a shard (changing it re-shards stored data), on-disk app paths, HTTP route declarations. |

## Rules to know

- **Tenant isolation:** build contexts with `RequestContext::new_without_auth(tenant, namespace)` or take them from the request. `system_admin()` is for node start-up only.
- **Env vars:** do not read `PLEXSPACES_*` elsewhere. Call `config_manager::initialize()` and read the `ReleaseSpec`.
- **Config vs env:** runtime settings let a non-empty env value win. Security inputs (JWT key, mTLS paths) let the file win and the environment only fills blanks.
- **Namespace grants:** `authorize_namespace(ns)` decides a grant. `derive_in_namespace(ns)` builds a derived context; never build one with `new_without_auth`.

## Example

```rust
use plexspaces_common::{RequestContext, RequestContextExt};

let ctx = RequestContext::new_without_auth("acme".into(), "prod".into());
assert_eq!(ctx.tenant_id(), "acme");
```

## Notes

- Release YAML is parsed by `plexspaces-node` (`crates/node/src/config`), not here.
- `RequestContextExt` and `ServiceNameExt` are traits because the receivers are foreign proto types.

## Related docs

- [Security](../../docs/security.md): namespaces, reserved tenants, failed-auth limiter, route tables.
- [Architecture](../../docs/architecture.md) and [concepts](../../docs/concepts.md).
- [Metrics](../../docs/metrics.md) and [detailed design](../../docs/detailed-design.md#event-bus-outbox-and-background-tasks).
