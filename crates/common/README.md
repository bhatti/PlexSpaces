# plexspaces-common

**Purpose**: Small shared building blocks that sit directly above `plexspaces-proto` and have no other PlexSpaces dependencies, so every higher crate can use them without cycles.

## Modules

| Module | Responsibility |
|--------|----------------|
| `config_manager` | `PLEXSPACES_*` env names, `get_env`, and `initialize(&mut ReleaseSpec)`, the single place where env overrides and defaults are applied to a release spec |
| `metrics_config` | Validation for `RuntimeConfig.metrics` histogram quantiles (used by the node YAML loader and the metrics recorder) |
| `release_config` | `create_default_release_config`, the default `ReleaseSpec` used by the CLI |
| `security_validator` | JWT / mTLS startup validation and mTLS certificate generation |
| `request_context`, `request_context_ext` | `RequestContext` (the proto message) and its builder/accessor extension trait; tenant and namespace for every operation. The context carries the caller's namespace grant (`allowed_namespaces`); `authorize_namespace(ns)` decides it, `can_see_namespace(ns)` is the same decision as a boolean row predicate for in-memory list filters, `derive_in_namespace(ns)` authorizes and returns the caller's context in `ns` keeping `auth_enabled` and the grant (never build a derived context with `new_without_auth`), `from_auth(skeleton, auth_enabled, default_tenant_id)` builds a context from a proto skeleton, and `RequestContextError::NamespaceNotAllowed` is the refusal (gRPC `PermissionDenied` / HTTP 403) |
| `auth_layer` | `AuthLayerApplied`: the request extension that proves a request passed the node's authentication layer and records whether that layer authenticates (`new`, `auth_enabled`, `of(&extensions)`). The layers insert it (and remove a planted one first); services read it and a request without it is treated as not authenticated. The actor crate re-exports it |
| `content_disposition` | `attachment_content_disposition(name)`: the `Content-Disposition` value for downloading a file, from the last path segment of the name, cut to 200 characters, with an ASCII `filename` fallback and a percent-encoded UTF-8 `filename*`; used by every surface that serves a stored file |
| `service_link_url` | `validate_service_link_base_url` (a service link's `base_url` holds no userinfo, query or fragment: it is shown to tenant admins), `canonical_service_link_base_url` (the trimmed, validated form a link is stored in: lower-case scheme and host, no default port, no trailing slash on a bare origin) and `without_userinfo_and_query` (what a reader below the system scope is shown) |
| `scope_names` | Tenant, namespace and application-id name validation, `validate_tenant_name(name, auth_enabled)` and `RESERVED_TENANT_NAMES` (`plexspaces-node`, `__other__`, `system` and `INTERNAL_PUBLICATION_TENANT`, matched ignoring ASCII case; the no-auth tenant `default` is reserved too when authentication is on and usable when it is off), `ALLOWED_NAMESPACES_HEADER` (`x-allowed-namespaces`), `namespace_grant_covers` (the one grant rule behind `JwtClaims::allows_namespace` and `authorize_namespace`), `namespaces_grant_lists` (the same rule as the set a grant may list: `None` when it may name the empty namespace, else its non-empty entries, possibly none; the shape of `DiscoverOptions.namespaces`), `allowed_namespaces_header_value` / `parse_allowed_namespaces_header` (the `x-allowed-namespaces` wire form), and `validate_namespace_entries` (a list of names or `"*"`, at most 64 entries) shared by every namespace-grant issuance path, and `normalize_namespace_entries` (sorted, deduplicated, `"*"` subsumes names) applied when a list is stored |
| `app_storage` | Where deployed WASM applications live on disk (`<wasm_apps_directory>/<tenant>/<application_id>/`): paths built from validated names, removal re-checks the canonical location (`app_storage_dir`, `remove_app_storage_dir`) |
| `object_type` | `parse_object_type`: the object type names callers pass to the object registry |
| `storage_encoding` | Encodings shared by the storage backends: tenant-safe key segments (`key_segment`, `decode_key_segment`) and SQL placeholders (`numbered_placeholders`) |
| `service_name_ext` | `ServiceNameExt` helpers on the proto `ServiceName` enum |
| `clock` | `Clock` (epoch milliseconds, injected wherever a timestamp is compared), `SystemClock`, and the thread-safe `ManualClock` (`advance`, `set`) that tests move instead of sleeping; the single definition re-exported by `plexspaces-channel` |
| `retry` | Exponential backoff with jitter over the proto `RetryPolicy` |
| `circuit_breaker` | Circuit breaker over the proto circuit-breaker config |
| `storage_config` | Shared database backend resolution |
| `stable_hash` | `stable_bucket`, the FNV-1a shard of a key used by sharded GSI keys (workflow recovery index, journaling reminders indexes); fixed across processes, platforms and releases, so changing it re-shards stored data |
| `virtual_actor_config`, `activation_strategy` | Defaults and parsing for virtual-actor configuration |
| `node_address` | Canonical and dialable node address helpers |
| `keyvalue_store` | The `KeyValueStore` trait and error types |
| `paging` | Keyset paging shared by every list: `v1.` + hex page-token codec with a length bound and typed `PageTokenError`, tenant/namespace `check_scope`, `clamp_page_size` and `requested_page_size` (services and HTTP query parameters) and `validate_storage_limit` (storages), `overfetch_limit` and `Page::from_overfetch`; a storage supplies only its own key bytes (`join_key_fields` / `split_key_fields`). See [Paging](../../docs/detailed-design.md#paging) and [Page tokens](../../docs/security.md#page-tokens) |
| `test_helpers` | Service-availability probes for integration tests (feature `test-helpers`) |

## Notes

- Release files are loaded from YAML by `plexspaces-node` (`crates/node/src/config`); this crate does not parse release files.
- `RequestContextExt` and `ServiceNameExt` are traits because the receivers are foreign proto types.

## References

- [Architecture](../../docs/architecture.md)
- [Security](../../docs/security.md)
- [Metrics](../../docs/metrics.md)
