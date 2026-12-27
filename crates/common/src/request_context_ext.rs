// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Extension trait giving the proto `RequestContext` its constructors, accessors and namespace
//! grant checks. The proto type is the only context type, so methods are added by trait.
//! `user_id` and `correlation_id` follow proto style: empty string means absent. Builder
//! methods take `self` and return the context.

use std::collections::HashMap;

use plexspaces_proto::common::v1::RequestContext;

use crate::request_context::RequestContextError;

/// Tenant that owns every request of a node that runs with authentication disabled.
///
/// Tenant isolation is mandatory, so storage keyed by tenant (journal, channels, task router)
/// rejects an empty tenant; with auth disabled there is no token to take a tenant from, and
/// this constant stands in for it.
pub const NO_AUTH_TENANT_ID: &str = "default";

/// Tenant of an application deployed without an authenticated request (a startup or file-copy
/// deploy, the release config): the tenant its spec names, else [`NO_AUTH_TENANT_ID`] when
/// authentication is disabled. With authentication enabled and no tenant in the spec there is
/// none (`None`): a deployment never gets an empty or guessed tenant.
///
/// The one rule shared by deployment and by the node's own start and stop of those
/// applications, so both name the same `(tenant, application)`.
pub fn unauthenticated_deploy_tenant(spec_tenant: &str, auth_disabled: bool) -> Option<String> {
    if !spec_tenant.is_empty() {
        Some(spec_tenant.to_string())
    } else if auth_disabled {
        Some(NO_AUTH_TENANT_ID.to_string())
    } else {
        None
    }
}

/// Constructors, accessors and builders for `RequestContext`; import it to call them.
pub trait RequestContextExt: Sized {
    // ========== Smart constructors ==========

    /// Create a new `RequestContext` with the given tenant_id, namespace, and auth setting.
    ///
    /// Returns an error if `auth_enabled` is true and `tenant_id` is empty.
    #[allow(clippy::new_ret_no_self)]
    fn new(
        tenant_id: String,
        namespace: String,
        auth_enabled: bool,
    ) -> Result<RequestContext, RequestContextError>;

    /// Create a `RequestContext` with `auth_enabled = false`.
    ///
    /// Use this in tests and non-auth scenarios. For production with auth enabled,
    /// use [`RequestContextExt::new`] to get validation.
    fn new_without_auth(tenant_id: String, namespace: String) -> RequestContext;

    /// The one way to express a cross-tenant system scan: an empty tenant and namespace with
    /// the admin flag set.
    ///
    /// Every other request belongs to a non-empty tenant (see [`NO_AUTH_TENANT_ID`]); scoped
    /// storage and the actor factory reject an empty tenant, and stores that support
    /// cross-tenant discovery (object registry, node registry, scheduler) recognise this
    /// context by its admin flag. Use it only for node-internal background work, never for
    /// anything derived from a client request.
    fn system_admin() -> RequestContext;

    /// The context deployed (guest) code acts under: `tenant_id`, its own `namespace`, and the
    /// grant "own namespace plus `extra_namespaces`".
    ///
    /// `auth_enabled` is true whatever the node's auth mode, because the grant is the
    /// application's declared confinement, not a caller's login. The result is neither admin
    /// nor internal; the tenant is never part of the grant; a `"*"` or empty entry in
    /// `extra_namespaces` is dropped, so deployed code never holds a wildcard.
    ///
    /// Decision: one constructor shared by every host that runs guest code, so the confinement
    /// cannot differ per host. Rejected alternative: `new_without_auth` plus a per-registry rule
    /// (unrestricted by construction, so a missed host is open).
    fn deployed_code(
        tenant_id: String,
        namespace: String,
        extra_namespaces: &[String],
    ) -> RequestContext;

    /// Create a `RequestContext` from what the auth layer verified (multi-tenancy entry point).
    ///
    /// `skeleton` is the proto message carrying the request's identity: its `tenant_id`,
    /// `namespace`, `user_id`, `admin`, `allowed_namespaces` (the caller's verified grant, see
    /// [`authorize_namespace`](RequestContextExt::authorize_namespace)) and `headers`
    /// (propagation headers) are used; every other field is ignored and filled fresh (request id,
    /// timestamp, `internal = false`), and `auth_enabled` is the explicit parameter. Empty
    /// strings mean "absent", the proto convention.
    ///
    /// If `auth_enabled` is true, the tenant must be non-empty. Otherwise the tenant of the
    /// skeleton, else `default_tenant_id`, else [`NO_AUTH_TENANT_ID`] is used, so scoped storage
    /// never sees an empty tenant.
    ///
    /// With authentication on, the FINAL namespace (whatever source it came from) must be covered
    /// by the grant when non-empty, else the result is
    /// [`RequestContextError::NamespaceNotAllowed`]. An empty namespace is left to the
    /// per-service `authorize_namespace` calls, because many methods name none.
    ///
    /// Decision: the identity arrives as a proto `RequestContext` skeleton, not as positional
    /// arguments (tenant, namespace, user, admin, grant, headers), so a new identity field is
    /// added in the proto once and cannot be passed in the wrong position. Rejected alternatives:
    /// positional arguments (six strings and flags are easy to swap), and refusing the empty
    /// namespace here (the namespace-less user and node calls would break; the service that
    /// needs one decides).
    fn from_auth(
        skeleton: RequestContext,
        auth_enabled: bool,
        default_tenant_id: Option<String>,
    ) -> Result<RequestContext, RequestContextError>;

    // ========== Accessors ==========

    /// Returns `tenant_id` as `&str`.
    fn tenant_id(&self) -> &str;

    /// Returns `namespace` as `&str`.
    fn namespace(&self) -> &str;

    /// Returns `user_id` as `Option<&str>` (`None` when the field is empty).
    fn user_id(&self) -> Option<&str>;

    /// Returns `request_id` as `&str`.
    fn request_id(&self) -> &str;

    /// Returns `correlation_id` as `Option<&str>` (`None` when the field is empty).
    fn correlation_id(&self) -> Option<&str>;

    /// Returns `true` when the admin flag is set.
    fn is_admin(&self) -> bool;

    /// Returns `true` when the verified caller holds `role` (always `false` without
    /// authentication, where no role is vouched for).
    fn has_role(&self, role: &str) -> bool;

    /// Returns `true` when the internal flag is set.
    fn is_internal(&self) -> bool;

    /// Returns `true` for a caller whose requests are subject to the authentication checks:
    /// authentication is on and the context is neither admin nor internal.
    fn is_restricted(&self) -> bool;

    /// Returns `true` when authentication is on and the context is not the system scope.
    /// Unlike [`is_restricted`](RequestContextExt::is_restricted), a tenant admin is still scoped:
    /// it never gains another tenant's data.
    fn is_scoped_to_tenant(&self) -> bool;

    /// Returns `true` for the cross-tenant system scope built by
    /// [`system_admin`](RequestContextExt::system_admin): an admin context with no tenant.
    fn is_system_admin(&self) -> bool;

    /// Returns `true` when this context should skip namespace filtering.
    ///
    /// This is true when the context is admin or internal AND the namespace is empty,
    /// which allows cross-namespace administrative/system queries.
    fn should_skip_namespace_filter(&self) -> bool;

    /// Whether the caller may reach namespace `ns` of this context's tenant.
    ///
    /// Design decision: the grant rides in the context (`allowed_namespaces`, stamped from the
    /// verified claims by the auth layers), so every service decides with the one rule
    /// [`crate::namespace_grant_covers`] instead of re-reading headers. Rejected alternatives:
    /// per-handler checks only (a missed handler is open) and services reading the layer's
    /// request extension (node-call proof is invisible to metadata-only readers).
    ///
    /// - `auth_enabled == false` (tests, auth-off nodes, the WASM host) and the system scope
    ///   ([`is_system_admin`](RequestContextExt::is_system_admin)): unrestricted.
    /// - Admin: every namespace of the context's own tenant, including the empty one.
    /// - A held `"*"` (a wildcard token, or a delegated node call, which carries it) covers every
    ///   namespace including the empty one, like an admin.
    /// - Otherwise `ns` must be non-empty and listed; an empty list (including an absent header)
    ///   reaches nothing.
    ///
    /// # Errors
    /// [`RequestContextError::NamespaceNotAllowed`], which services map to `PermissionDenied`
    /// (gRPC) or 403 (HTTP). The decision uses only the grant and the name, so it is identical
    /// for an existing and a missing resource, and the error never lists the grant.
    fn authorize_namespace(&self, ns: &str) -> Result<(), RequestContextError>;

    /// Whether a row in namespace `ns` may be shown to this caller: the row predicate of every
    /// read-only list that filters in memory, exactly
    /// [`authorize_namespace`](RequestContextExt::authorize_namespace) as a boolean.
    ///
    /// Decision: one predicate, the point rule itself, so a filtered list and a point read
    /// cannot disagree (a row with an empty namespace is shown only to a caller who may name the
    /// empty namespace). Lists that can push the filter into a storage query use
    /// `plexspaces_common::namespaces_grant_lists` instead, to keep paging exact. Rejected
    /// alternative: each list matching the caller's grant against its rows itself (the rule
    /// would be restated per list, and a list could disagree with the point read about a row
    /// with an empty namespace or about the wildcard).
    fn can_see_namespace(&self, ns: &str) -> bool;

    /// The context for work in namespace `ns` on behalf of this caller: authorizes `ns` (see
    /// [`authorize_namespace`](RequestContextExt::authorize_namespace)), then returns a copy
    /// whose namespace is `ns` and which keeps everything else, notably `auth_enabled` and the
    /// grant. A derived context therefore stays restricted; building one with
    /// [`new_without_auth`](RequestContextExt::new_without_auth) instead would silently make the
    /// derived work unrestricted.
    ///
    /// # Errors
    /// [`RequestContextError::NamespaceNotAllowed`], exactly as `authorize_namespace`.
    fn derive_in_namespace(&self, ns: &str) -> Result<RequestContext, RequestContextError>;

    // ========== Header / metadata accessors ==========

    /// Get a propagation header value by name (case-insensitive).
    fn get_header(&self, name: &str) -> Option<&str>;

    /// Returns `true` if the named propagation header exists.
    fn has_header(&self, name: &str) -> bool;

    /// Returns the Bearer token from the `authorization` header (without the `Bearer ` prefix).
    fn bearer_token(&self) -> Option<&str>;

    /// Returns an API key stored as a query parameter (`apikey-query:<name>`).
    fn api_key_query(&self, param_name: &str) -> Option<&str>;

    /// Returns all actual HTTP headers (excludes internal `apikey-query:*` entries).
    fn http_headers(&self) -> HashMap<&str, &str>;

    /// Returns all API key query parameters as `(param_name, key_value)` pairs.
    fn api_key_query_params(&self) -> HashMap<&str, &str>;

    /// Get a metadata value.
    fn get_metadata(&self, key: &str) -> Option<&String>;

    /// Returns `true` if the metadata map contains the given key.
    fn has_metadata(&self, key: &str) -> bool;

    // ========== Builders ==========

    /// Set namespace (builder pattern).
    fn with_namespace(self, namespace: String) -> RequestContext;

    /// Set user_id (builder pattern).
    fn with_user_id(self, user_id: String) -> RequestContext;

    /// Set correlation_id (builder pattern).
    fn with_correlation_id(self, correlation_id: String) -> RequestContext;

    /// Add a metadata entry (builder pattern).
    fn with_metadata(self, key: String, value: String) -> RequestContext;

    /// Set a propagation header; name is lowercased per HTTP/2 convention (builder pattern).
    fn with_header(self, name: String, value: String) -> RequestContext;

    /// Attach a Bearer token (`authorization: Bearer <token>`) (builder pattern).
    fn with_bearer_token(self, token: String) -> RequestContext;

    /// Attach an API key via header (builder pattern).
    fn with_api_key_header(self, header_name: String, key: String) -> RequestContext;

    /// Attach an API key via query parameter (stored as `apikey-query:<name>`) (builder pattern).
    fn with_api_key_query(self, param_name: String, key: String) -> RequestContext;

    /// Set multiple headers at once (builder pattern).
    fn with_headers(self, headers: HashMap<String, String>) -> RequestContext;

    /// Set the admin flag (builder pattern).
    fn with_admin(self, admin: bool) -> RequestContext;

    /// Set the internal flag (builder pattern).
    fn with_internal(self, internal: bool) -> RequestContext;
}

impl RequestContextExt for RequestContext {
    fn new(
        tenant_id: String,
        namespace: String,
        auth_enabled: bool,
    ) -> Result<RequestContext, RequestContextError> {
        if auth_enabled && tenant_id.is_empty() {
            return Err(RequestContextError::MissingTenantId);
        }
        Ok(make_context(tenant_id, namespace, auth_enabled))
    }

    fn new_without_auth(tenant_id: String, namespace: String) -> RequestContext {
        make_context(tenant_id, namespace, false)
    }

    fn system_admin() -> RequestContext {
        make_context(String::new(), String::new(), false).with_admin(true)
    }

    fn deployed_code(
        tenant_id: String,
        namespace: String,
        extra_namespaces: &[String],
    ) -> RequestContext {
        let mut ctx = make_context(tenant_id, namespace, true);
        let own = std::iter::once(&ctx.namespace).chain(extra_namespaces);
        let mut grant: Vec<String> = Vec::new();
        for entry in own {
            if !entry.is_empty() && entry != crate::NAMESPACE_WILDCARD && !grant.contains(entry) {
                grant.push(entry.clone());
            }
        }
        ctx.allowed_namespaces = grant;
        ctx
    }

    fn from_auth(
        skeleton: RequestContext,
        auth_enabled: bool,
        default_tenant_id: Option<String>,
    ) -> Result<RequestContext, RequestContextError> {
        let tenant_id = if auth_enabled {
            skeleton.tenant_id
        } else {
            Some(skeleton.tenant_id)
                .filter(|t| !t.is_empty())
                .or(default_tenant_id.filter(|t| !t.is_empty()))
                .unwrap_or_else(|| NO_AUTH_TENANT_ID.to_string())
        };
        // `new` refuses an empty tenant when authentication is on.
        let mut ctx = <RequestContext as RequestContextExt>::new(
            tenant_id,
            skeleton.namespace,
            auth_enabled,
        )?
        .with_admin(skeleton.admin)
        .with_user_id(skeleton.user_id)
        .with_headers(skeleton.headers);
        ctx.allowed_namespaces = skeleton.allowed_namespaces;
        ctx.roles = skeleton.roles;
        if !ctx.namespace.is_empty() {
            ctx.authorize_namespace(&ctx.namespace)?;
        }
        Ok(ctx)
    }

    // ========== Accessors ==========

    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    fn namespace(&self) -> &str {
        &self.namespace
    }

    fn user_id(&self) -> Option<&str> {
        if self.user_id.is_empty() {
            None
        } else {
            Some(self.user_id.as_str())
        }
    }

    fn request_id(&self) -> &str {
        &self.request_id
    }

    fn correlation_id(&self) -> Option<&str> {
        if self.correlation_id.is_empty() {
            None
        } else {
            Some(self.correlation_id.as_str())
        }
    }

    fn is_admin(&self) -> bool {
        self.admin
    }

    fn has_role(&self, role: &str) -> bool {
        self.auth_enabled && self.roles.iter().any(|held| held == role)
    }

    fn is_internal(&self) -> bool {
        self.internal
    }

    fn is_restricted(&self) -> bool {
        self.auth_enabled && !self.admin && !self.internal
    }

    fn is_scoped_to_tenant(&self) -> bool {
        self.auth_enabled && !self.is_system_admin()
    }

    fn is_system_admin(&self) -> bool {
        self.admin && self.tenant_id.is_empty()
    }

    fn should_skip_namespace_filter(&self) -> bool {
        (self.admin || self.internal) && self.namespace.is_empty()
    }

    fn authorize_namespace(&self, ns: &str) -> Result<(), RequestContextError> {
        if !self.auth_enabled
            || self.is_system_admin()
            || crate::namespace_grant_covers(&self.allowed_namespaces, self.admin, ns)
        {
            return Ok(());
        }
        Err(RequestContextError::NamespaceNotAllowed)
    }

    fn can_see_namespace(&self, ns: &str) -> bool {
        self.authorize_namespace(ns).is_ok()
    }

    fn derive_in_namespace(&self, ns: &str) -> Result<RequestContext, RequestContextError> {
        self.authorize_namespace(ns)?;
        Ok(self.clone().with_namespace(ns.to_string()))
    }

    // ========== Header / metadata accessors ==========

    fn get_header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_lowercase()).map(|s| s.as_str())
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers.contains_key(&name.to_lowercase())
    }

    fn bearer_token(&self) -> Option<&str> {
        self.headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
    }

    fn api_key_query(&self, param_name: &str) -> Option<&str> {
        self.headers
            .get(&format!("apikey-query:{}", param_name))
            .map(|s| s.as_str())
    }

    fn http_headers(&self) -> HashMap<&str, &str> {
        self.headers
            .iter()
            .filter(|(k, _)| !k.starts_with("apikey-query:"))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    fn api_key_query_params(&self) -> HashMap<&str, &str> {
        self.headers
            .iter()
            .filter_map(|(k, v)| {
                k.strip_prefix("apikey-query:")
                    .map(|name| (name, v.as_str()))
            })
            .collect()
    }

    fn get_metadata(&self, key: &str) -> Option<&String> {
        self.metadata.get(key)
    }

    fn has_metadata(&self, key: &str) -> bool {
        self.metadata.contains_key(key)
    }

    // ========== Builders ==========

    fn with_namespace(mut self, namespace: String) -> RequestContext {
        self.namespace = namespace;
        self
    }

    fn with_user_id(mut self, user_id: String) -> RequestContext {
        self.user_id = user_id;
        self
    }

    fn with_correlation_id(mut self, correlation_id: String) -> RequestContext {
        self.correlation_id = correlation_id;
        self
    }

    fn with_metadata(mut self, key: String, value: String) -> RequestContext {
        self.metadata.insert(key, value);
        self
    }

    fn with_header(mut self, name: String, value: String) -> RequestContext {
        self.headers.insert(name.to_lowercase(), value);
        self
    }

    fn with_bearer_token(self, token: String) -> RequestContext {
        self.with_header("authorization".to_string(), format!("Bearer {}", token))
    }

    fn with_api_key_header(self, header_name: String, key: String) -> RequestContext {
        self.with_header(header_name, key)
    }

    fn with_api_key_query(self, param_name: String, key: String) -> RequestContext {
        self.with_header(format!("apikey-query:{}", param_name), key)
    }

    fn with_headers(mut self, headers: HashMap<String, String>) -> RequestContext {
        for (k, v) in headers {
            self.headers.insert(k.to_lowercase(), v);
        }
        self
    }

    fn with_admin(mut self, admin: bool) -> RequestContext {
        self.admin = admin;
        self
    }

    fn with_internal(mut self, internal: bool) -> RequestContext {
        self.internal = internal;
        self
    }
}

/// Internal helper: construct a `RequestContext` with a fresh request_id and timestamp.
fn make_context(tenant_id: String, namespace: String, auth_enabled: bool) -> RequestContext {
    use chrono::Utc;
    use ulid::Ulid;

    let now = Utc::now();
    RequestContext {
        tenant_id,
        namespace,
        user_id: String::new(),
        request_id: Ulid::new().to_string(),
        correlation_id: String::new(),
        timestamp: Some(prost_types::Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        metadata: HashMap::new(),
        headers: HashMap::new(),
        admin: false,
        internal: false,
        auth_enabled,
        allowed_namespaces: Vec::new(),
        roles: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unauthenticated_deploy_takes_the_spec_tenant_else_the_no_auth_tenant_else_none() {
        assert_eq!(
            unauthenticated_deploy_tenant("acme", false).as_deref(),
            Some("acme")
        );
        assert_eq!(
            unauthenticated_deploy_tenant("acme", true).as_deref(),
            Some("acme")
        );
        assert_eq!(
            unauthenticated_deploy_tenant("", true).as_deref(),
            Some(NO_AUTH_TENANT_ID)
        );
        assert_eq!(unauthenticated_deploy_tenant("", false), None);
    }

    #[test]
    fn test_new_request_context() {
        let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "default".to_string());

        assert_eq!(ctx.tenant_id(), "tenant-123");
        assert_eq!(ctx.namespace(), "default");
        assert_eq!(ctx.user_id(), None);
        assert!(!ctx.request_id().is_empty());
        assert_eq!(ctx.correlation_id(), None);
    }

    #[test]
    fn test_with_namespace() {
        let ctx =
            RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string());
        assert_eq!(ctx.namespace(), "production");
    }

    #[test]
    fn test_with_user_id() {
        let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "default".to_string())
            .with_user_id("user-456".to_string());
        assert_eq!(ctx.user_id(), Some("user-456"));
    }

    #[test]
    fn test_with_correlation_id() {
        let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "default".to_string())
            .with_correlation_id("corr-789".to_string());
        assert_eq!(ctx.correlation_id(), Some("corr-789"));
    }

    #[test]
    fn test_with_metadata() {
        let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "default".to_string())
            .with_metadata("key1".to_string(), "value1".to_string())
            .with_metadata("key2".to_string(), "value2".to_string());

        assert_eq!(ctx.get_metadata("key1"), Some(&"value1".to_string()));
        assert_eq!(ctx.get_metadata("key2"), Some(&"value2".to_string()));
        assert!(ctx.has_metadata("key1"));
        assert!(!ctx.has_metadata("key3"));
    }

    #[test]
    fn test_builder_chain() {
        let ctx =
            RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string())
                .with_user_id("user-456".to_string())
                .with_correlation_id("corr-789".to_string())
                .with_metadata("source".to_string(), "api".to_string());

        assert_eq!(ctx.tenant_id(), "tenant-123");
        assert_eq!(ctx.namespace(), "production");
        assert_eq!(ctx.user_id(), Some("user-456"));
        assert_eq!(ctx.correlation_id(), Some("corr-789"));
        assert_eq!(ctx.get_metadata("source"), Some(&"api".to_string()));
    }

    #[test]
    fn test_new_auth_enabled_missing_tenant_id_includes_hint() {
        let result = RequestContext::new(String::new(), "ns".to_string(), true);
        assert!(matches!(result, Err(RequestContextError::MissingTenantId)));
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("PLEXSPACES_DISABLE_AUTH"),
            "MissingTenantId must include auth hint: {}",
            err
        );
    }

    #[test]
    fn test_from_proto_defaults() {
        // With the proto type as the canonical type, "from_proto" is just constructing the struct.
        // Validate that empty user_id/correlation_id => None via accessors.
        let ctx = RequestContext {
            tenant_id: "tenant-123".to_string(),
            namespace: "".to_string(),
            user_id: "".to_string(),
            request_id: "req-1".to_string(),
            correlation_id: "".to_string(),
            timestamp: None,
            metadata: HashMap::new(),
            headers: HashMap::new(),
            admin: false,
            internal: false,
            auth_enabled: false,
            allowed_namespaces: Vec::new(),
            roles: Vec::new(),
        };

        assert_eq!(ctx.tenant_id(), "tenant-123");
        assert_eq!(ctx.namespace(), "");
        assert_eq!(ctx.user_id(), None);
        assert_eq!(ctx.request_id(), "req-1");
        assert_eq!(ctx.correlation_id(), None);
    }

    #[test]
    fn test_builders_populate_fields() {
        let ctx =
            RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string())
                .with_user_id("user-456".to_string())
                .with_correlation_id("corr-789".to_string())
                .with_metadata("key1".to_string(), "value1".to_string());

        assert_eq!(ctx.tenant_id, "tenant-123");
        assert_eq!(ctx.namespace, "production");
        assert_eq!(ctx.user_id, "user-456");
        assert_eq!(ctx.correlation_id, "corr-789");
        assert_eq!(ctx.metadata.get("key1"), Some(&"value1".to_string()));
    }

    #[test]
    fn test_should_skip_namespace_filter() {
        let admin_ctx =
            RequestContext::new_without_auth("tenant1".to_string(), String::new()).with_admin(true);
        assert!(admin_ctx.should_skip_namespace_filter());

        let internal_ctx = RequestContext::new_without_auth("tenant1".to_string(), String::new())
            .with_internal(true);
        assert!(internal_ctx.should_skip_namespace_filter());

        let admin_with_ns =
            RequestContext::new_without_auth("tenant1".to_string(), "ns1".to_string())
                .with_admin(true);
        assert!(!admin_with_ns.should_skip_namespace_filter());

        let internal_with_ns =
            RequestContext::new_without_auth("tenant1".to_string(), "ns1".to_string())
                .with_internal(true);
        assert!(!internal_with_ns.should_skip_namespace_filter());

        let normal_ctx = RequestContext::new_without_auth("tenant1".to_string(), "ns1".to_string());
        assert!(!normal_ctx.should_skip_namespace_filter());

        let normal_empty_ns =
            RequestContext::new_without_auth("tenant1".to_string(), String::new());
        assert!(!normal_empty_ns.should_skip_namespace_filter());
    }

    #[test]
    fn test_clone() {
        let ctx1 =
            RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string())
                .with_user_id("user-456".to_string());
        let ctx2 = ctx1.clone();
        assert_eq!(ctx1.tenant_id(), ctx2.tenant_id());
        assert_eq!(ctx1.namespace(), ctx2.namespace());
        assert_eq!(ctx1.user_id(), ctx2.user_id());
    }

    #[test]
    fn test_with_bearer_token() {
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_bearer_token("eyJtoken".to_string());

        assert_eq!(ctx.bearer_token(), Some("eyJtoken"));
        assert_eq!(ctx.get_header("authorization"), Some("Bearer eyJtoken"));
    }

    #[test]
    fn test_with_api_key_header() {
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_api_key_header("x-api-key".to_string(), "sk-abc123".to_string());

        assert_eq!(ctx.get_header("x-api-key"), Some("sk-abc123"));
        assert!(ctx.has_header("x-api-key"));
        assert!(!ctx.has_header("x-nonexistent"));
    }

    #[test]
    fn test_with_api_key_query() {
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_api_key_query("api_key".to_string(), "sk-xyz".to_string());

        assert_eq!(ctx.api_key_query("api_key"), Some("sk-xyz"));
        assert_eq!(ctx.api_key_query("other"), None);
    }

    #[test]
    fn test_with_header() {
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_header("X-Custom-Header".to_string(), "value".to_string());

        assert_eq!(ctx.get_header("x-custom-header"), Some("value"));
        assert_eq!(ctx.get_header("X-Custom-Header"), Some("value"));
    }

    #[test]
    fn test_with_headers_bulk() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), "Bearer tok".to_string());
        headers.insert("X-API-Key".to_string(), "key123".to_string());

        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_headers(headers);

        assert_eq!(ctx.bearer_token(), Some("tok"));
        assert_eq!(ctx.get_header("x-api-key"), Some("key123"));
    }

    #[test]
    fn test_http_headers_excludes_query_keys() {
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string())
            .with_bearer_token("tok".to_string())
            .with_api_key_header("x-api-key".to_string(), "key1".to_string())
            .with_api_key_query("api_key".to_string(), "key2".to_string());

        let http_hdrs = ctx.http_headers();
        assert_eq!(http_hdrs.get("authorization"), Some(&"Bearer tok"));
        assert_eq!(http_hdrs.get("x-api-key"), Some(&"key1"));
        assert!(!http_hdrs.contains_key("apikey-query:api_key"));

        let query_params = ctx.api_key_query_params();
        assert_eq!(query_params.get("api_key"), Some(&"key2"));
    }

    #[test]
    fn test_from_auth_keeps_user_admin_headers_and_ignores_the_rest_of_the_skeleton() {
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer tok123".to_string());
        headers.insert("x-custom".to_string(), "val".to_string());

        let mut skel = skeleton("t1", "ns", false, &[])
            .with_user_id("user1".to_string())
            .with_headers(headers)
            .with_internal(true);
        skel.request_id = "forged-request-id".to_string();
        let ctx = RequestContext::from_auth(skel, false, None).unwrap();

        assert_eq!(ctx.tenant_id(), "t1");
        assert_eq!(ctx.user_id(), Some("user1"));
        assert_eq!(ctx.bearer_token(), Some("tok123"));
        assert_eq!(ctx.get_header("x-custom"), Some("val"));
        assert!(
            !ctx.is_internal(),
            "the skeleton cannot make a context internal"
        );
        assert_ne!(ctx.request_id(), "forged-request-id");
    }

    #[test]
    fn test_from_auth_auth_disabled_without_tenant_uses_no_auth_tenant() {
        let ctx = RequestContext::from_auth(skeleton("", "", false, &[]), false, None).unwrap();
        assert_eq!(ctx.tenant_id(), NO_AUTH_TENANT_ID);
        assert_eq!(ctx.namespace(), "");

        let defaulted =
            RequestContext::from_auth(skeleton("", "", false, &[]), false, Some("dflt".into()))
                .unwrap();
        assert_eq!(defaulted.tenant_id(), "dflt");
    }

    #[test]
    fn test_from_auth_auth_disabled_tenant_from_request() {
        let ctx = RequestContext::from_auth(
            skeleton("tenant-from-jwt", "ns-from-request", false, &[]),
            false,
            None,
        )
        .unwrap();
        assert_eq!(ctx.tenant_id(), "tenant-from-jwt");
        assert_eq!(ctx.namespace(), "ns-from-request");
    }

    #[test]
    fn test_from_auth_auth_enabled_missing_tenant_fails() {
        let result = RequestContext::from_auth(skeleton("", "ns", false, &["ns"]), true, None);
        assert!(matches!(result, Err(RequestContextError::MissingTenantId)));
    }

    #[test]
    fn test_from_auth_auth_enabled_tenant_required() {
        let ctx = RequestContext::from_auth(
            skeleton("tenant-required", "ns", false, &["ns"]),
            true,
            None,
        )
        .unwrap();
        assert_eq!(ctx.tenant_id(), "tenant-required");
        assert_eq!(ctx.namespace(), "ns");
    }

    #[test]
    fn test_from_auth_namespace_from_request_only() {
        let ctx = RequestContext::from_auth(
            skeleton("t1", "app-namespace", false, &[]),
            false,
            Some("default-tenant".to_string()),
        )
        .unwrap();
        assert_eq!(
            ctx.tenant_id(),
            "t1",
            "the skeleton tenant wins over the default"
        );
        assert_eq!(ctx.namespace(), "app-namespace");
    }

    #[test]
    fn system_admin_is_an_admin_context_without_tenant_or_namespace() {
        let ctx = RequestContext::system_admin();
        assert!(ctx.is_admin());
        assert_eq!(ctx.tenant_id(), "");
        assert_eq!(ctx.namespace(), "");
        assert!(ctx.should_skip_namespace_filter());
        assert!(ctx.is_system_admin());
        assert!(!RequestContext::new_without_auth(String::new(), String::new()).is_system_admin());
        assert!(!RequestContext::new_without_auth("t".into(), String::new())
            .with_admin(true)
            .is_system_admin());
    }

    #[test]
    fn test_from_auth_namespace_empty_defaults_to_empty() {
        let ctx = RequestContext::from_auth(skeleton("t1", "", false, &[]), false, None).unwrap();
        assert_eq!(ctx.namespace(), "");
    }

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    /// The proto skeleton `from_auth` takes: identity fields only.
    fn skeleton(tenant: &str, ns: &str, admin: bool, held: &[&str]) -> RequestContext {
        let mut skel =
            RequestContext::new_without_auth(tenant.to_string(), ns.to_string()).with_admin(admin);
        skel.allowed_namespaces = list(held);
        skel
    }

    /// An authenticated context of tenant `t1` with the given grant.
    fn authed(admin: bool, held: &[&str]) -> RequestContext {
        RequestContext::from_auth(skeleton("t1", "", admin, held), true, None).unwrap()
    }

    #[test]
    fn authorize_namespace_follows_the_grant_table() {
        // (context, namespace, allowed)
        let cases: Vec<(RequestContext, &str, bool)> = vec![
            (authed(false, &["a", "b"]), "a", true),
            (authed(false, &["a", "b"]), "c", false),
            (authed(false, &["a", "b"]), "", false),
            (authed(false, &["*"]), "anything", true),
            // A held wildcard covers the empty namespace like an admin.
            (authed(false, &["*"]), "", true),
            (authed(false, &[]), "a", false),
            (authed(true, &[]), "a", true),
            (authed(true, &[]), "", true),
            // Without authentication nothing is restricted.
            (
                RequestContext::new_without_auth("t1".into(), "x".into()),
                "x",
                true,
            ),
            (RequestContext::system_admin(), "any", true),
            (RequestContext::system_admin(), "", true),
        ];
        for (ctx, ns, allowed) in cases {
            assert_eq!(
                ctx.can_see_namespace(ns),
                allowed,
                "the row predicate is the point rule as a boolean for {ns:?}"
            );
            let result = ctx.authorize_namespace(ns);
            if allowed {
                assert!(result.is_ok(), "{ns:?} should be allowed");
            } else {
                assert!(
                    matches!(result, Err(RequestContextError::NamespaceNotAllowed)),
                    "{ns:?} should be refused"
                );
            }
        }
    }

    #[test]
    fn from_auth_validates_the_final_non_empty_namespace_only() {
        let build = |ns: &str, held: &[&str]| {
            RequestContext::from_auth(skeleton("t1", ns, false, held), true, None)
        };
        assert!(build("a", &["a"]).is_ok());
        assert!(matches!(
            build("b", &["a"]),
            Err(RequestContextError::NamespaceNotAllowed)
        ));
        assert!(matches!(
            build("b", &[]),
            Err(RequestContextError::NamespaceNotAllowed)
        ));
        // An empty namespace builds; the per-service authorize_namespace call decides.
        let ctx = build("", &["a"]).unwrap();
        assert!(matches!(
            ctx.authorize_namespace(""),
            Err(RequestContextError::NamespaceNotAllowed)
        ));
    }

    fn is_denied<T>(result: &Result<T, RequestContextError>) -> bool {
        matches!(result, Err(RequestContextError::NamespaceNotAllowed))
    }

    #[test]
    fn derive_in_namespace_authorizes_then_keeps_the_grant_and_auth() {
        // Restricted: the derived context is in the new namespace and stays restricted.
        let derived = authed(false, &["a", "b"]).derive_in_namespace("b").unwrap();
        assert_eq!(derived.namespace(), "b");
        assert_eq!(derived.tenant_id(), "t1");
        assert!(derived.auth_enabled);
        assert_eq!(derived.allowed_namespaces, list(&["a", "b"]));
        assert!(is_denied(&derived.authorize_namespace("c").map(|_| ())));
        assert!(is_denied(&derived.derive_in_namespace("c")));

        // Refused namespaces, the empty one and an empty grant (no claim).
        assert!(is_denied(&authed(false, &["a"]).derive_in_namespace("b")));
        assert!(is_denied(&authed(false, &["a"]).derive_in_namespace("")));
        assert!(is_denied(&authed(false, &[]).derive_in_namespace("a")));

        // Wildcard and admin reach everything, including the empty namespace.
        assert!(authed(false, &["*"]).derive_in_namespace("zzz").is_ok());
        assert!(authed(false, &["*"]).derive_in_namespace("").is_ok());
        assert!(authed(true, &[]).derive_in_namespace("zzz").is_ok());
        assert!(authed(true, &[]).derive_in_namespace("").is_ok());
    }

    #[test]
    fn derive_in_namespace_without_auth_or_in_the_system_scope_is_unrestricted() {
        let off = RequestContext::new_without_auth("t1".into(), "x".into());
        assert_eq!(off.derive_in_namespace("any").unwrap().namespace(), "any");
        let system = RequestContext::system_admin()
            .derive_in_namespace("any")
            .unwrap();
        assert_eq!((system.namespace(), system.tenant_id()), ("any", ""));
        assert!(system.is_system_admin());
    }

    #[test]
    fn two_tenants_keep_their_own_tenant_and_grant() {
        let t1_admin = authed(true, &[]);
        let t2 = RequestContext::from_auth(skeleton("t2", "", false, &["a"]), true, None).unwrap();
        // An admin is an admin of its own tenant only: its derived contexts stay in t1.
        let derived = t1_admin.derive_in_namespace("a").unwrap();
        assert_eq!(derived.tenant_id(), "t1");
        assert_ne!(derived.tenant_id(), t2.tenant_id());
        // The other tenant's restricted grant does not widen with the neighbour's admin flag.
        assert!(t2.derive_in_namespace("a").is_ok());
        assert!(is_denied(&t2.derive_in_namespace("b")));
        assert!(!t2.derive_in_namespace("a").unwrap().admin);
    }

    #[test]
    fn deployed_code_context_covers_own_and_extra_namespaces_only() {
        let ctx = RequestContext::deployed_code("t1".into(), "own".into(), &list(&["extra"]));
        assert_eq!((ctx.tenant_id(), ctx.namespace()), ("t1", "own"));
        assert!(ctx.authorize_namespace("own").is_ok());
        assert!(ctx.authorize_namespace("extra").is_ok());
        assert!(is_denied(&ctx.authorize_namespace("other")));
        assert!(is_denied(&ctx.authorize_namespace("")));
        assert!(ctx.derive_in_namespace("extra").is_ok());
        assert!(is_denied(&ctx.derive_in_namespace("other")));
    }

    #[test]
    fn deployed_code_context_is_an_authenticated_non_admin_scoped_to_its_namespace() {
        let ctx = RequestContext::deployed_code("t1".into(), "own".into(), &[]);
        assert!(ctx.auth_enabled);
        assert!(!ctx.is_admin() && !ctx.is_internal() && !ctx.is_system_admin());
        assert_eq!(ctx.allowed_namespaces, list(&["own"]));
    }

    #[test]
    fn a_tenant_admin_is_scoped_to_its_tenant_but_not_restricted() {
        let tenant_admin =
            RequestContext::deployed_code("t1".into(), "own".into(), &[]).with_admin(true);
        assert!(!tenant_admin.is_restricted());
        assert!(tenant_admin.is_scoped_to_tenant());
        let system = RequestContext::system_admin();
        assert!(!system.is_restricted() && !system.is_scoped_to_tenant());
        let mut system_with_auth = system;
        system_with_auth.auth_enabled = true;
        assert!(!system_with_auth.is_scoped_to_tenant());
        let plain = RequestContext::deployed_code("t1".into(), "own".into(), &[]);
        assert!(plain.is_restricted() && plain.is_scoped_to_tenant());
        let no_auth = RequestContext::new_without_auth("t1".into(), "ns".into());
        assert!(!no_auth.is_restricted() && !no_auth.is_scoped_to_tenant());
    }

    #[test]
    fn only_an_authenticated_non_admin_non_internal_caller_is_restricted() {
        let deployed = RequestContext::deployed_code("t1".into(), "own".into(), &[]);
        assert!(deployed.is_restricted());
        assert!(!RequestContext::new_without_auth("t1".into(), "ns".into()).is_restricted());
        assert!(!RequestContext::system_admin().is_restricted());
        assert!(!deployed.clone().with_admin(true).is_restricted());
        let mut internal = deployed;
        internal.internal = true;
        assert!(!internal.is_restricted());
    }

    #[test]
    fn deployed_code_context_never_holds_a_wildcard_or_empty_entry() {
        let ctx =
            RequestContext::deployed_code("t1".into(), "own".into(), &list(&["*", "", "own"]));
        assert_eq!(ctx.allowed_namespaces, list(&["own"]));
        assert!(is_denied(&ctx.authorize_namespace("anything")));
        let no_own = RequestContext::deployed_code("t1".into(), String::new(), &list(&["x"]));
        assert_eq!(no_own.allowed_namespaces, list(&["x"]));
        assert!(is_denied(&no_own.authorize_namespace("")));
    }

    #[test]
    fn the_denial_never_lists_the_grant() {
        let err = authed(false, &["secret-ns"])
            .authorize_namespace("other")
            .unwrap_err();
        assert!(!err.to_string().contains("secret-ns"), "{err}");
        assert_eq!(
            err.code(),
            plexspaces_proto::common::v1::RequestContextErrorCode::RequestContextErrorNamespaceNotAllowed
        );
    }
}
