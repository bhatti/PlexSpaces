# plexspaces-common

**Purpose**: Small shared building blocks that sit directly above `plexspaces-proto` and have no other PlexSpaces dependencies, so every higher crate can use them without cycles.

## Modules

| Module | Responsibility |
|--------|----------------|
| `config_manager` | `PLEXSPACES_*` env names, `get_env`, and `initialize(&mut ReleaseSpec)`, the single place where env overrides and defaults are applied to a release spec |
| `metrics_config` | Validation for `RuntimeConfig.metrics` histogram quantiles (used by the node YAML loader and the metrics recorder) |
| `release_config` | `create_default_release_config`, the default `ReleaseSpec` used by the CLI |
| `security_validator` | JWT / mTLS startup validation and mTLS certificate generation |
| `request_context`, `request_context_ext` | `RequestContext` (the proto message) and its builder/accessor extension trait; tenant and namespace for every operation. The context carries the caller's namespace grant (`allowed_namespaces`); `authorize_namespace(ns)` decides it, `can_see_namespace(ns)` is the same decision as a boolean row predicate for in-memory list filters, `derive_in_namespace(ns)` authorizes and returns the caller's context in `ns` keeping `auth_enabled` and the grant (never build a derived context with `new_without_auth`), `from_auth(skeleton, auth_enabled, default_tenant_id)` builds a context from a proto skeleton, and `RequestContextError::NamespaceNotAllowed` is the refusal (gRPC `PermissionDenied` / HTTP 403). Two caller predicates: `is_restricted()` (authentication on and the context neither admin nor internal; decides what a caller may learn, for example the fixed text of a failed remote hop) and `is_scoped_to_tenant()` (authentication on and not the system scope; a tenant admin stays scoped; decides what a caller may reach). See [Security](../../docs/security.md#link-monitor-unlink-demonitor) |
| `app_grant` | `AppGrant { allowed_service_links, allowed_namespaces }`: what a deployed application declared that its guest code may reach beyond itself, as one typed value from `ApplicationSpec` to the wasm-runtime hosts (defined here because `plexspaces-application` and `plexspaces-wasm-runtime` both depend on this crate). `RequestContextExt::deployed_code(tenant, namespace, extras)` turns the namespaces into the guest's context: `auth_enabled` always true, not admin, not internal, grant = own namespace plus extras (a `*` or empty entry is dropped). See [Security](../../docs/security.md#namespaces-confine-api-callers-and-deployed-code) |
| `auth_layer` | `AuthLayerApplied`: the request extension that proves a request passed the node's authentication layer and records whether that layer authenticates (`new`, `auth_enabled`, `of(&extensions)`). The layers insert it (and remove a planted one first); services read it and a request without it is treated as not authenticated. The actor crate re-exports it. The module also holds the failed-auth limiter's two typed signals: `CountedAuthFailure` (a response extension: the failure counts toward the per-address limit) and `AuthDecision` (a request extension; `AuthDecision::report(&extensions, counted_failure)` tells its receiver, the `AuthDecisionSink` trait, that the layer decided, which frees the request's in-flight slot). See [Security: Failed-auth limiter](../../docs/security.md#failed-auth-limiter) |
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
| `node_address` | Canonical and dialable node address helpers, and the thin-node id helpers (`THIN_NODE_ID_PREFIX`, `thin_node_id`, `thin_node_address`, `is_thin_node_id`): thin nodes are told apart by id, never by address, and no full node may register an id with the prefix |
| `keyvalue_store` | The `KeyValueStore` trait and error types |
| `paging` | Keyset paging shared by every list: `v1.` + hex page-token codec with a length bound and typed `PageTokenError`, tenant/namespace `check_scope`, `clamp_page_size`, `page_window` (offset and limit) and `requested_page_size` (services and HTTP query parameters) and `validate_storage_limit` (storages), `overfetch_limit` and `Page::from_overfetch`; a storage supplies only its own key bytes (`join_key_fields` / `split_key_fields`). See [Paging](../../docs/detailed-design.md#paging) and [Page tokens](../../docs/security.md#page-tokens) |
| `response_headers` | `insert_hardening_headers(headers, policy)` with `DOWNLOAD_POLICY`, `TENANT_PAGE_POLICY` and `DASHBOARD_PAGE_POLICY`: `nosniff`, `Referrer-Policy: no-referrer` and a `Content-Security-Policy` that a handler-set policy is never replaced by; one helper for the node, blob and dashboard servers |
| `http_route` | `RouteDecl { method, path, access, handler, source }` and `RouteAccess::{Public { reason }, Authenticated }`: the one declaration of an HTTP route that each registering crate lists in a table (`DASHBOARD_HTTP_ROUTES`, `BLOB_HTTP_ROUTES`, the node's `NODE_PUBLIC_ROUTES`). The gateway skips authentication only for `Public` rows; `requires_token`, `is_public_for` (a `HEAD` is the `GET` of its row) and `assert_unique` are its helpers. See [Security: Route tables](../../docs/security.md#route-tables) |

## Notes

- Release files are loaded from YAML by `plexspaces-node` (`crates/node/src/config`); this crate does not parse release files.
- `RequestContextExt` and `ServiceNameExt` are traits because the receivers are foreign proto types.

## References

- [Architecture](../../docs/architecture.md)
- [Security](../../docs/security.md)
- [Metrics](../../docs/metrics.md)
