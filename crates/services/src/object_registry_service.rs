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

//! # Object Registry gRPC Service Handler
//!
//! Implements the `ObjectRegistry` tonic service trait so the registry is
//! accessible over the network from SDKs, WIT components, and peer nodes.
//!
//! ## Key behaviours
//! - `register`: supports `enforce_unique_alias`; returns `existing_grpc_address`
//!   and `existing_object_id` on alias conflict so callers can forward directly.
//! - `lookup`: routes to alias-based lookup when `alias` is set in the request.
//! - `discover`: maps DiscoverRequest fields (including the namespace filter and keyset cursor) to the service-trait `discover()`.
//! - `heartbeat` / `batch_heartbeat`: update `last_heartbeat` and reset failure count.
//! - `list_object_types`: returns exact per-type counts by paging through `discover`.

use async_trait::async_trait;
use plexspaces_actor::grpc_request_context::{
    authorize, authorize_if_canonical, derive, listable_namespaces,
};
use plexspaces_actor::object_registry::ObjectRegistryError;
use plexspaces_actor::{DiscoverCursor, DiscoverOptions, ServiceLocator as ServiceLocatorTrait};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{
    object_registry_server::ObjectRegistry as ObjectRegistryGrpc, BatchHeartbeatRequest,
    BatchHeartbeatResponse, DiscoverRequest, DiscoverResponse, HeartbeatRequest, HeartbeatResponse,
    ListObjectTypesRequest, ListObjectTypesResponse, LookupRequest, LookupResponse, ObjectType,
    ObjectTypeSummary, RegisterRequest, RegisterResponse, UnregisterRequest, UnregisterResponse,
};
use plexspaces_service_traits::{DiscoverPage, DiscoverQuery, ObjectRegistry, RegisterResult};
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tracing::instrument;

/// Registrations read per page when `list_object_types` counts the registry.
const OBJECT_TYPE_COUNT_PAGE: usize = plexspaces_common::MAX_PAGE_SIZE;

/// Counts every registration visible to `ctx` per object type, and in total.
///
/// Exact whatever the size of the registry: keyset pages of `page_size`, so memory holds one
/// page. Decision: count through the existing `discover` pages, which every backend already
/// scopes by tenant and namespace set. Rejected alternative: a server-side COUNT ... GROUP BY
/// (it avoids reading the rows, but needs a new registry-trait method implemented and kept
/// scope-correct by each backend).
async fn count_by_type(
    registry: &dyn ObjectRegistry,
    ctx: &RequestContext,
    namespaces: Option<&[String]>,
    page_size: usize,
) -> Result<(std::collections::HashMap<i32, i64>, i64), Box<dyn std::error::Error + Send + Sync>> {
    let mut type_counts = std::collections::HashMap::new();
    let mut total = 0i64;
    let mut cursor = DiscoverCursor::First;
    loop {
        let page = registry
            .discover(
                ctx,
                DiscoverOptions {
                    cursor: Some(cursor),
                    limit: page_size,
                    namespaces: namespaces.map(<[String]>::to_vec),
                    ..Default::default()
                },
            )
            .await?;
        for registration in &page {
            *type_counts.entry(registration.object_type).or_default() += 1;
        }
        total += page.len() as i64;
        match page.last() {
            Some(last) if page.len() == page_size => cursor = DiscoverCursor::after(last),
            _ => return Ok((type_counts, total)),
        }
    }
}

/// Maps a registry failure to a status: the caller's invalid input is `INVALID_ARGUMENT`,
/// anything else is internal.
fn registry_status(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Status {
    match error.downcast_ref::<ObjectRegistryError>() {
        Some(ObjectRegistryError::InvalidInput(message)) => {
            Status::invalid_argument(message.clone())
        }
        // The backend's own text (table names, connection details) stays in the log.
        _ => {
            tracing::error!(%error, "object registry call failed");
            Status::internal("object registry failure")
        }
    }
}

/// gRPC handler for the ObjectRegistry service.
///
/// Wraps the `Arc<dyn ObjectRegistry>` service-trait and the `ServiceLocator`
/// so it can authenticate requests and resolve context.
pub struct ObjectRegistryServiceImpl {
    registry: Arc<dyn ObjectRegistry>,
    service_locator: Arc<dyn ServiceLocatorTrait>,
}

impl ObjectRegistryServiceImpl {
    /// A handler serving `registry`; `service_locator` resolves request contexts.
    pub fn new(
        registry: Arc<dyn ObjectRegistry>,
        service_locator: Arc<dyn ServiceLocatorTrait>,
    ) -> Self {
        Self {
            registry,
            service_locator,
        }
    }

    /// Registers `reg` unless an active registration already holds its alias, in which case the
    /// existing holder's address and id are returned for the caller to forward to.
    async fn register_with_unique_alias(
        &self,
        ctx: &RequestContext,
        reg: plexspaces_proto::object_registry::v1::ObjectRegistration,
        request_id: &str,
    ) -> Result<Response<RegisterResponse>, Status> {
        match self
            .registry
            .register_with_unique_alias(ctx, reg.clone(), true)
            .await
        {
            Ok(RegisterResult::Registered) => Ok(Response::new(RegisterResponse {
                request_id: request_id.to_string(),
                registration: Some(reg),
                created: true,
                ..Default::default()
            })),
            Ok(RegisterResult::AlreadyExists {
                grpc_address,
                object_id,
            }) => Ok(Response::new(RegisterResponse {
                request_id: request_id.to_string(),
                registration: None,
                created: false,
                existing_grpc_address: grpc_address,
                existing_object_id: object_id,
            })),
            Err(e) => Err(registry_status(e.as_ref())),
        }
    }

    /// The caller's `RequestContext` from gRPC metadata, with its grant, before any body field
    /// is applied (see [`in_body_tenant`]).
    ///
    /// With auth enabled the tenant comes only from the authenticated headers; a request
    /// without one is rejected rather than trusting the body.
    ///
    /// The admin flag of the request is kept as the layer stamped it: it is set from a
    /// tenant-bound JWT claim, and only the system scope (an admin with no tenant, built by
    /// node-internal code) may cross tenants. A tenant admin sees its own tenant.
    async fn caller_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<RequestContext, Status> {
        crate::request_context_from_grpc_request(
            metadata,
            extensions,
            &std::collections::HashMap::new(),
            &self.service_locator,
        )
        .await
        .map_err(|e| {
            plexspaces_actor::request_context_status(
                &e,
                plexspaces_actor::FallbackStatus::Unauthenticated,
                "",
            )
        })
    }

    /// The context of a point operation (register, unregister, lookup, heartbeat): the
    /// namespace the request names (the caller's header, else the body), authorized against the
    /// caller's grant together with the body namespace and the namespace embedded in each
    /// canonical object id. An empty namespace is refused for a caller without a wildcard.
    /// Decision: one chokepoint before any registry call, so a denial is identical for an
    /// existing and a missing object and has no side effect. Rejected: building the context from
    /// the body with `new_without_auth` (unrestricted by definition).
    async fn point_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
        body: &Named<'_>,
    ) -> Result<RequestContext, Status> {
        point_in(&self.caller_context(metadata, extensions).await?, body)
    }

    /// The scope of a tenant-wide read (discover, list object types): the context plus the
    /// namespaces to restrict the storage query to. A named namespace is authorized like a point
    /// operation. An empty one is FILTERED for a restricted caller (see [`listable_namespaces`]).
    ///
    /// The second value has the shape of `DiscoverOptions.namespaces`: `None` filters nothing,
    /// `Some(empty)` (a caller allowed no namespace) matches no row, which every backend answers
    /// with an empty page. Decision: the registry applies the typed scope, so this function has
    /// no "read nothing" case of its own that a new list handler could forget. The empty
    /// namespace is authorized once, by `listable_namespaces`; the caller's context already has an
    /// empty namespace here (the header wins over the body, and both are empty), so no
    /// derived context is needed.
    async fn list_scope(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
        body: &Named<'_>,
    ) -> Result<(RequestContext, Option<Vec<String>>), Status> {
        let caller = self.caller_context(metadata, extensions).await?;
        authorize_named(&caller, body)?;
        let named = named_namespace(&caller, body.namespace);
        if !named.is_empty() {
            return Ok((
                in_body_tenant(derive(&caller, named)?, body.tenant_id),
                None,
            ));
        }
        let scope = listable_namespaces(&caller);
        Ok((in_body_tenant(caller, body.tenant_id), scope))
    }
}

/// The context of one point operation for an already built `caller`: authorizes what `body`
/// names, then derives the context of the namespace it works in. A batch builds the caller once
/// and derives per entry.
fn point_in(caller: &RequestContext, body: &Named<'_>) -> Result<RequestContext, Status> {
    authorize_named(caller, body)?;
    let ctx = derive(caller, named_namespace(caller, body.namespace))?;
    Ok(in_body_tenant(ctx, body.tenant_id))
}

/// With auth disabled there is no token, so an explicit tenant in the request body selects the
/// tenant (otherwise the request belongs to the no-auth tenant). With auth enabled the body
/// never names the tenant.
fn in_body_tenant(mut ctx: RequestContext, body_tenant_id: &str) -> RequestContext {
    if !ctx.auth_enabled && !body_tenant_id.is_empty() {
        ctx.tenant_id = body_tenant_id.to_string();
    }
    ctx
}

/// What a request names besides its caller: tenant and namespace fields of the body and the
/// object ids (which may embed a namespace).
struct Named<'a> {
    tenant_id: &'a str,
    namespace: &'a str,
    object_ids: &'a [&'a str],
}

/// The namespace a request works in: the caller's own (header) when it has one, else the body's.
fn named_namespace<'a>(caller: &'a RequestContext, body_namespace: &'a str) -> &'a str {
    if caller.namespace().is_empty() {
        body_namespace
    } else {
        caller.namespace()
    }
}

/// Refuses a body namespace or the namespace of an object id outside the caller's grant, also
/// when the header namespace wins: a request naming a namespace it may not reach is refused,
/// not silently re-routed.
///
/// Decision: only an id that parses as a canonical actor id names a namespace. Registry ids are
/// arbitrary strings (`worker@host`) and the registry keys by the context's namespace, never by
/// an embedded one, so an unparsable id carries nothing to authorize. Rejected alternative: the
/// strict `authorize_embedded` of actor routing (it would refuse legitimate registry ids).
fn authorize_named(caller: &RequestContext, body: &Named<'_>) -> Result<(), Status> {
    if !body.namespace.is_empty() {
        authorize(caller, body.namespace)?;
    }
    body.object_ids
        .iter()
        .try_for_each(|id| authorize_if_canonical(caller, id))
}

#[async_trait]
impl ObjectRegistryGrpc for ObjectRegistryServiceImpl {
    /// Register or update an object registration.
    ///
    /// When `enforce_unique_alias` is set and an active registration already holds
    /// the same alias, returns `existing_grpc_address` / `existing_object_id` so the
    /// caller can forward directly without a re-registration.
    #[instrument(skip(self, request), name = "object_registry_grpc_register")]
    async fn register(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        let mut reg = body
            .registration
            .ok_or_else(|| Status::invalid_argument("registration is required"))?;

        let ctx = self
            .point_context(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &reg.tenant_id,
                    namespace: &reg.namespace,
                    object_ids: &[&reg.object_id],
                },
            )
            .await?;

        // A tenant's row is refused when it is a NODE row or an application naming another node,
        // else stored with this node's id and address, auth on or off, as on the WASM door
        // (docs/security.md, "Application registrations").
        if !ctx.is_system_admin() {
            let Some(config) = self.service_locator.get_node_config().await else {
                return Err(Status::failed_precondition(
                    "registrations need the node configuration",
                ));
            };
            let address = plexspaces_common::advertised_grpc_address(&config);
            plexspaces_actor::object_registrations::admit_tenant_registration(
                &mut reg, &config.id, &address,
            )
            .map_err(|refusal| Status::permission_denied(refusal.message()))?;
        }

        if body.enforce_unique_alias {
            return self
                .register_with_unique_alias(&ctx, reg, &body.request_id)
                .await;
        }

        match self.registry.register(&ctx, reg.clone()).await {
            Ok(()) => Ok(Response::new(RegisterResponse {
                request_id: body.request_id.clone(),
                registration: Some(reg),
                created: true,
                ..Default::default()
            })),
            Err(e) => Err(registry_status(e.as_ref())),
        }
    }

    #[instrument(skip(self, request), name = "object_registry_grpc_unregister")]
    async fn unregister(
        &self,
        request: Request<UnregisterRequest>,
    ) -> Result<Response<UnregisterResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        let ctx = self
            .point_context(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &body.tenant_id,
                    namespace: &body.namespace,
                    object_ids: &[&body.object_id],
                },
            )
            .await?;

        let object_type = ObjectType::try_from(body.object_type)
            .ok()
            .filter(|t| *t != ObjectType::ObjectTypeUnspecified)
            .ok_or_else(|| Status::invalid_argument("object_type is required"))?;

        match self
            .registry
            .unregister(&ctx, object_type, &body.object_id)
            .await
        {
            Ok(()) => Ok(Response::new(UnregisterResponse {
                request_id: body.request_id.clone(),
                unregistered: true,
            })),
            // The typed error decides, never its text: a storage failure whose message happens
            // to say "not found" must not read as a successful no-op.
            Err(e) => match e.downcast_ref::<ObjectRegistryError>() {
                Some(ObjectRegistryError::ObjectNotFound(_)) => {
                    Ok(Response::new(UnregisterResponse {
                        request_id: body.request_id.clone(),
                        unregistered: false,
                    }))
                }
                _ => Err(registry_status(e.as_ref())),
            },
        }
    }

    /// Lookup a single object by ID or by alias.
    ///
    /// When `alias` is non-empty in the request, routes to `lookup_by_alias`;
    /// otherwise uses the standard `lookup` by `object_id`.
    #[instrument(skip(self, request), name = "object_registry_grpc_lookup")]
    async fn lookup(
        &self,
        request: Request<LookupRequest>,
    ) -> Result<Response<LookupResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        // An alias embeds the namespace it was minted for ("{type}:{name}:{namespace}:{tenant}"),
        // but the lookup is keyed by the context's namespace, so the context decides.
        let ctx = self
            .point_context(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &body.tenant_id,
                    namespace: &body.namespace,
                    object_ids: &[&body.object_id],
                },
            )
            .await?;

        // Alias-based lookup takes precedence.
        if !body.alias.is_empty() {
            return match self.registry.lookup_by_alias(&ctx, &body.alias).await {
                Ok(Some(reg)) => Ok(Response::new(LookupResponse {
                    request_id: body.request_id.clone(),
                    registration: Some(reg),
                    found: true,
                })),
                Ok(None) => Ok(Response::new(LookupResponse {
                    request_id: body.request_id.clone(),
                    registration: None,
                    found: false,
                })),
                Err(e) => Err(registry_status(e.as_ref())),
            };
        }

        // Standard object_id lookup: ids are unique per object type, so the type is required.
        let object_type = ObjectType::try_from(body.object_type)
            .ok()
            .filter(|t| *t != ObjectType::ObjectTypeUnspecified)
            .ok_or_else(|| Status::invalid_argument("object_type is required"))?;
        let object_type = Some(object_type);
        match self
            .registry
            .lookup(&ctx, &body.object_id, object_type)
            .await
        {
            Ok(Some(reg)) => Ok(Response::new(LookupResponse {
                request_id: body.request_id.clone(),
                registration: Some(reg),
                found: true,
            })),
            Ok(None) => Ok(Response::new(LookupResponse {
                request_id: body.request_id.clone(),
                registration: None,
                found: false,
            })),
            Err(e) => Err(registry_status(e.as_ref())),
        }
    }

    #[instrument(skip(self, request), name = "object_registry_grpc_discover")]
    async fn discover(
        &self,
        request: Request<DiscoverRequest>,
    ) -> Result<Response<DiscoverResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();

        // Derive tenant/namespace: prefer auth headers, fall back to filter fields.
        let scope = self
            .list_scope(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &body.tenant_id,
                    namespace: &body.namespace,
                    object_ids: &[],
                },
            )
            .await?;

        let DiscoverQuery {
            mut options,
            page_size,
        } = DiscoverQuery::from_request(&body)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let (ctx, namespaces) = scope;
        options.namespaces = namespaces;

        match self.registry.discover(&ctx, options).await {
            Ok(fetched) => Ok(Response::new(
                DiscoverPage::new(fetched, page_size).into_response(body.request_id),
            )),
            Err(e) => Err(registry_status(e.as_ref())),
        }
    }

    #[instrument(skip(self, request), name = "object_registry_grpc_heartbeat")]
    async fn heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        let ctx = self
            .point_context(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &body.tenant_id,
                    namespace: &body.namespace,
                    object_ids: &[&body.object_id],
                },
            )
            .await?;

        let object_type =
            ObjectType::try_from(body.object_type).unwrap_or(ObjectType::ObjectTypeUnspecified);

        match self
            .registry
            .heartbeat(&ctx, object_type, &body.object_id)
            .await
        {
            Ok(()) => Ok(Response::new(HeartbeatResponse {
                request_id: body.request_id.clone(),
                accepted: true,
                registration: None,
            })),
            Err(e) => {
                let msg = e.to_string().to_lowercase();
                if msg.contains("not found") || msg.contains("does not exist") {
                    Ok(Response::new(HeartbeatResponse {
                        request_id: body.request_id.clone(),
                        accepted: false,
                        registration: None,
                    }))
                } else {
                    Err(registry_status(e.as_ref()))
                }
            }
        }
    }

    #[instrument(skip(self, request), name = "object_registry_grpc_batch_heartbeat")]
    async fn batch_heartbeat(
        &self,
        request: Request<BatchHeartbeatRequest>,
    ) -> Result<Response<BatchHeartbeatResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        let mut results = Vec::with_capacity(body.heartbeats.len());
        let mut success_count = 0i32;
        let mut failure_count = 0i32;

        // The caller is built once; every entry is authorized and derived from it before any is
        // applied, so a refused batch changes nothing. A batch usually repeats a few namespaces,
        // so the derived context is memoized per distinct namespace instead of rebuilt (grant
        // included) for every entry; each entry is still authorized on its own.
        let caller = self.caller_context(&metadata, &extensions).await?;
        let mut derived: std::collections::HashMap<&str, RequestContext> =
            std::collections::HashMap::new();
        let mut contexts = Vec::with_capacity(body.heartbeats.len());
        for hb in &body.heartbeats {
            let named = Named {
                tenant_id: &hb.tenant_id,
                namespace: &hb.namespace,
                object_ids: &[&hb.object_id],
            };
            authorize_named(&caller, &named)?;
            let namespace = named_namespace(&caller, &hb.namespace);
            if !derived.contains_key(namespace) {
                derived.insert(namespace, derive(&caller, namespace)?);
            }
            contexts.push(in_body_tenant(derived[namespace].clone(), &hb.tenant_id));
        }

        for (hb, ctx) in body.heartbeats.into_iter().zip(contexts) {
            let object_type =
                ObjectType::try_from(hb.object_type).unwrap_or(ObjectType::ObjectTypeUnspecified);
            let accepted = self
                .registry
                .heartbeat(&ctx, object_type, &hb.object_id)
                .await
                .is_ok();
            if accepted {
                success_count += 1;
            } else {
                failure_count += 1;
            }
            results.push(HeartbeatResponse {
                request_id: ulid::Ulid::new().to_string(),
                accepted,
                registration: None,
            });
        }

        Ok(Response::new(BatchHeartbeatResponse {
            request_id: ulid::Ulid::new().to_string(),
            results,
            success_count,
            failure_count,
        }))
    }

    #[instrument(skip(self, request), name = "object_registry_grpc_list_object_types")]
    async fn list_object_types(
        &self,
        request: Request<ListObjectTypesRequest>,
    ) -> Result<Response<ListObjectTypesResponse>, Status> {
        let (metadata, extensions, body) = request.into_parts();
        let scope = self
            .list_scope(
                &metadata,
                &extensions,
                &Named {
                    tenant_id: &body.tenant_id,
                    namespace: &body.namespace,
                    object_ids: &[],
                },
            )
            .await?;
        let (ctx, namespaces) = scope;
        let (type_counts, total_count) = count_by_type(
            self.registry.as_ref(),
            &ctx,
            namespaces.as_deref(),
            OBJECT_TYPE_COUNT_PAGE,
        )
        .await
        .map_err(|e| registry_status(e.as_ref()))?;

        let summaries = type_counts
            .into_iter()
            .map(|(ot, count)| ObjectTypeSummary {
                object_type: ot,
                count,
                health_counts: Default::default(),
            })
            .collect::<Vec<_>>();

        Ok(Response::new(ListObjectTypesResponse {
            request_id: body.request_id.clone(),
            summaries,
            total_count,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use std::sync::Arc;

    /// The node the service under test runs on.
    const OWN_NODE: &str = "node1";
    const OWN_NODE_ADDRESS: &str = "http://node1:8000";

    async fn make_service() -> ObjectRegistryServiceImpl {
        make_service_with_auth(false).await
    }

    /// A service over an in-memory registry; with `auth_enabled` the switch is frozen as the
    /// node does, so another test's `PLEXSPACES_DISABLE_AUTH` cannot flip it.
    async fn make_service_with_auth(auth_enabled: bool) -> ObjectRegistryServiceImpl {
        build_service(auth_enabled, true).await
    }

    async fn build_service(
        auth_enabled: bool,
        with_node_config: bool,
    ) -> ObjectRegistryServiceImpl {
        let repo = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        let registry = Arc::new(ObjectRegistryImpl::new(repo));
        let locator = Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        if auth_enabled {
            locator.freeze_auth_disabled(false).unwrap();
        }
        locator
            .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
                disable_auth: !auth_enabled,
                ..Default::default()
            })
            .await.expect("valid security config");
        if with_node_config {
            locator
                .register_node_config(plexspaces_proto::node::v1::NodeConfig {
                    id: OWN_NODE.to_string(),
                    grpc_address: OWN_NODE_ADDRESS.to_string(),
                    ..Default::default()
                })
                .await;
        }
        ObjectRegistryServiceImpl::new(
            registry as Arc<dyn ObjectRegistry>,
            locator as Arc<dyn ServiceLocatorTrait>,
        )
    }

    fn reg(id: &str, tenant: &str, ns: &str) -> ObjectRegistration {
        ObjectRegistration {
            object_id: id.to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            grpc_address: "http://test:8000".to_string(),
            tenant_id: tenant.to_string(),
            namespace: ns.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_register_and_lookup() {
        let svc = make_service().await;
        let registration = reg("actor-1", "t1", "ns1");

        let req = Request::new(RegisterRequest {
            registration: Some(registration.clone()),
            enforce_unique_alias: false,
            ..Default::default()
        });
        let resp = svc.register(req).await.unwrap().into_inner();
        assert!(resp.created);

        let lookup = Request::new(LookupRequest {
            object_id: "actor-1".to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            tenant_id: "t1".to_string(),
            namespace: "ns1".to_string(),
            ..Default::default()
        });
        let found = svc.lookup(lookup).await.unwrap().into_inner();
        assert!(found.found);
        assert_eq!(found.registration.unwrap().object_id, "actor-1");
    }

    #[tokio::test]
    async fn counting_object_types_is_exact_across_pages() {
        let svc = make_service().await;
        let ctx = RequestContext::new_without_auth("t1".to_string(), "ns1".to_string());
        for n in 0..5 {
            svc.registry
                .register(&ctx, reg(&format!("actor-{n}"), "t1", "ns1"))
                .await
                .unwrap();
        }
        let mut service = reg("svc-1", "t1", "ns1");
        service.object_type = ObjectType::ObjectTypeService as i32;
        svc.registry.register(&ctx, service).await.unwrap();

        // Page size 2 does not divide 6, and 3 does: both must count every entry once.
        for page_size in [2, 3, 100] {
            let (counts, total) = count_by_type(svc.registry.as_ref(), &ctx, None, page_size)
                .await
                .unwrap();
            assert_eq!(total, 6, "page size {page_size}");
            assert_eq!(counts[&(ObjectType::ObjectTypeActor as i32)], 5);
            assert_eq!(counts[&(ObjectType::ObjectTypeService as i32)], 1);
        }
    }

    #[tokio::test]
    async fn lookup_and_unregister_require_an_object_type() {
        let svc = make_service().await;

        let lookup = svc
            .lookup(Request::new(LookupRequest {
                object_id: "actor-1".to_string(),
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(lookup.code(), tonic::Code::InvalidArgument);

        let unregister = svc
            .unregister(Request::new(UnregisterRequest {
                object_id: "actor-1".to_string(),
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(unregister.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_lookup_by_alias() {
        let svc = make_service().await;
        let mut registration = reg("actor-alias", "t1", "ns1");
        registration.alias = "Counter:worker:ns1:t1".to_string();

        let req = Request::new(RegisterRequest {
            registration: Some(registration),
            enforce_unique_alias: false,
            ..Default::default()
        });
        svc.register(req).await.unwrap();

        let lookup = Request::new(LookupRequest {
            alias: "Counter:worker:ns1:t1".to_string(),
            tenant_id: "t1".to_string(),
            namespace: "ns1".to_string(),
            ..Default::default()
        });
        let found = svc.lookup(lookup).await.unwrap().into_inner();
        assert!(found.found);
        assert_eq!(found.registration.unwrap().object_id, "actor-alias");
    }

    #[tokio::test]
    async fn test_register_enforce_unique_alias_conflict() {
        let svc = make_service().await;
        let mut r1 = reg("actor-a", "t1", "ns1");
        r1.alias = "Counter:w:ns1:t1".to_string();
        r1.health_status =
            plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusHealthy as i32;

        svc.register(Request::new(RegisterRequest {
            registration: Some(r1),
            enforce_unique_alias: true,
            ..Default::default()
        }))
        .await
        .unwrap();

        let mut r2 = reg("actor-b", "t1", "ns1");
        r2.alias = "Counter:w:ns1:t1".to_string();

        let resp = svc
            .register(Request::new(RegisterRequest {
                registration: Some(r2),
                enforce_unique_alias: true,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(!resp.created);
        assert_eq!(resp.existing_object_id, "actor-a");
    }

    #[tokio::test]
    async fn test_unregister() {
        let svc = make_service().await;
        svc.register(Request::new(RegisterRequest {
            registration: Some(reg("actor-del", "t1", "ns1")),
            ..Default::default()
        }))
        .await
        .unwrap();

        let resp = svc
            .unregister(Request::new(UnregisterRequest {
                object_id: "actor-del".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                request_id: ulid::Ulid::new().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.unregistered);

        // Lookup should now return not found.
        let found = svc
            .lookup(Request::new(LookupRequest {
                object_id: "actor-del".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!found.found);
    }

    #[tokio::test]
    async fn test_heartbeat_accepted() {
        let svc = make_service().await;
        svc.register(Request::new(RegisterRequest {
            registration: Some(reg("actor-hb", "t1", "ns1")),
            ..Default::default()
        }))
        .await
        .unwrap();

        let resp = svc
            .heartbeat(Request::new(HeartbeatRequest {
                object_id: "actor-hb".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.accepted);
    }

    #[tokio::test]
    async fn test_discover() {
        let svc = make_service().await;
        for i in 0..3 {
            svc.register(Request::new(RegisterRequest {
                registration: Some(reg(&format!("actor-{}", i), "t1", "ns1")),
                ..Default::default()
            }))
            .await
            .unwrap();
        }

        let resp = svc
            .discover(Request::new(DiscoverRequest {
                object_type: ObjectType::ObjectTypeActor as i32,
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                page_size: 10,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.registrations.len(), 3);
    }

    async fn discover_page(
        svc: &impl ObjectRegistryGrpc,
        tenant: &str,
        page_token: &str,
    ) -> Result<DiscoverResponse, Status> {
        svc.discover(Request::new(DiscoverRequest {
            object_type: ObjectType::ObjectTypeActor as i32,
            tenant_id: tenant.to_string(),
            namespace: "ns1".to_string(),
            page_size: 2,
            page_token: page_token.to_string(),
            ..Default::default()
        }))
        .await
        .map(|response| response.into_inner())
    }

    #[tokio::test]
    async fn test_discover_follows_page_tokens_to_the_end() {
        let svc = make_service().await;
        for i in 0..5 {
            svc.register(Request::new(RegisterRequest {
                registration: Some(reg(&format!("actor-{i}"), "t1", "ns1")),
                ..Default::default()
            }))
            .await
            .unwrap();
        }

        let (mut seen, mut token) = (Vec::new(), String::new());
        loop {
            let page = discover_page(&svc, "t1", &token).await.unwrap();
            assert!(page.registrations.len() <= 2);
            seen.extend(page.registrations.into_iter().map(|r| r.object_id));
            assert_eq!(page.has_more, !page.next_page_token.is_empty());
            if !page.has_more {
                break;
            }
            token = page.next_page_token;
        }

        assert_eq!(
            seen,
            ["actor-0", "actor-1", "actor-2", "actor-3", "actor-4"]
        );
    }

    #[tokio::test]
    async fn discover_pages_through_maximum_length_keys() {
        use plexspaces_actor::{DiscoverCursor, MAX_KEY_FIELD_LEN, MAX_TOKEN_LEN};
        let svc = make_service().await;
        let tenant = "t".repeat(MAX_KEY_FIELD_LEN);
        let namespace = "n".repeat(MAX_KEY_FIELD_LEN);
        let ids: Vec<String> = (0..3)
            .map(|i| format!("{i}{}", "x".repeat(MAX_KEY_FIELD_LEN - 1)))
            .collect();
        for id in &ids {
            svc.register(Request::new(RegisterRequest {
                registration: Some(reg(id, &tenant, &namespace)),
                ..Default::default()
            }))
            .await
            .unwrap();
        }

        let (mut seen, mut token, mut longest) = (Vec::new(), String::new(), 0);
        loop {
            let page = svc
                .discover(Request::new(DiscoverRequest {
                    object_type: ObjectType::ObjectTypeActor as i32,
                    tenant_id: tenant.clone(),
                    namespace: namespace.clone(),
                    page_size: 1,
                    page_token: token.clone(),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            seen.extend(page.registrations.into_iter().map(|r| r.object_id));
            longest = longest.max(page.next_page_token.len());
            if !page.has_more {
                break;
            }
            token = page.next_page_token;
        }

        assert_eq!(seen, ids);
        // Three maximal fields, a one-digit type: the token is close to, never over, the bound.
        assert!(
            longest > 2 * 3 * MAX_KEY_FIELD_LEN && longest <= MAX_TOKEN_LEN,
            "{longest}"
        );
        let cursor = DiscoverCursor::from_token(&token).unwrap();
        assert_eq!(cursor.key().unwrap().object_id, ids[1]);
    }

    #[tokio::test]
    async fn register_rejects_a_key_longer_than_the_token_bound() {
        let svc = make_service().await;
        let too_long = "x".repeat(plexspaces_actor::MAX_KEY_FIELD_LEN + 1);

        let status = svc
            .register(Request::new(RegisterRequest {
                registration: Some(reg(&too_long, "t1", "ns1")),
                ..Default::default()
            }))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn discover_rejects_sort_options_it_cannot_honour() {
        let svc = make_service().await;
        for (sort_by, descending) in [("created_at", false), ("object_id", false), ("", true)] {
            let status = svc
                .discover(Request::new(DiscoverRequest {
                    tenant_id: "t1".to_string(),
                    namespace: "ns1".to_string(),
                    sort_by: sort_by.to_string(),
                    descending,
                    ..Default::default()
                }))
                .await
                .unwrap_err();
            assert_eq!(
                status.code(),
                tonic::Code::InvalidArgument,
                "{sort_by} {descending}"
            );
        }
    }

    #[tokio::test]
    async fn discover_filters_by_a_set_of_health_statuses() {
        use plexspaces_proto::object_registry::v1::HealthStatus;
        let svc = make_service().await;
        let statuses = [
            HealthStatus::HealthStatusHealthy,
            HealthStatus::HealthStatusDegraded,
            HealthStatus::HealthStatusDead,
        ];
        for (i, status) in statuses.iter().enumerate() {
            svc.register(Request::new(RegisterRequest {
                registration: Some(ObjectRegistration {
                    health_status: status.clone() as i32,
                    ..reg(&format!("actor-{i}"), "t1", "ns1")
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        }

        let page = svc
            .discover(Request::new(DiscoverRequest {
                tenant_id: "t1".to_string(),
                namespace: "ns1".to_string(),
                health_status: HealthStatus::HealthStatusDead as i32,
                health_statuses: vec![
                    HealthStatus::HealthStatusHealthy as i32,
                    HealthStatus::HealthStatusDegraded as i32,
                ],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        let ids: Vec<_> = page
            .registrations
            .iter()
            .map(|r| r.object_id.as_str())
            .collect();
        assert_eq!(ids, ["actor-0", "actor-1", "actor-2"]);
    }

    #[tokio::test]
    async fn test_discover_rejects_a_foreign_or_malformed_page_token() {
        let svc = make_service().await;
        for tenant in ["t1", "t2"] {
            for i in 0..3 {
                svc.register(Request::new(RegisterRequest {
                    registration: Some(reg(&format!("actor-{i}"), tenant, "ns1")),
                    ..Default::default()
                }))
                .await
                .unwrap();
            }
        }
        let token_of_t2 = discover_page(&svc, "t2", "").await.unwrap().next_page_token;
        assert!(!token_of_t2.is_empty());

        for token in [token_of_t2.as_str(), "not-a-token"] {
            let status = discover_page(&svc, "t1", token).await.unwrap_err();
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{token}");
        }
    }

    // ---- Namespace authorization through the real entry points ----

    use plexspaces_actor::namespace_test_callers::{
        assert_outcome, denied_message, request, Caller, Case, CALLERS, OTHER, OWN, TENANT,
    };
    use tonic::Code;

    /// The alias of actor `n` of `namespace` in a [`seeded`] service.
    fn alias_of(namespace: &str, n: usize) -> String {
        format!("alias-{namespace}-{n}")
    }

    /// The service holds `count` actors in each of `namespaces` (tenant `TENANT`).
    async fn seeded(namespaces: &[&str], count: usize) -> Arc<ObjectRegistryServiceImpl> {
        let svc = make_service_with_auth(true).await;
        for ns in namespaces {
            let ctx = RequestContext::new_without_auth(TENANT.to_string(), ns.to_string());
            for n in 0..count {
                let mut registration = reg(&format!("actor-{n}"), TENANT, ns);
                registration.alias = alias_of(ns, n);
                svc.registry.register(&ctx, registration).await.unwrap();
            }
        }
        Arc::new(svc)
    }

    /// A request of a table caller without a namespace header, holding `grant` instead of the
    /// table's own when given.
    fn unscoped<T>(caller: &Caller, grant: Option<&str>, message: T) -> Request<T> {
        let mut call = request(caller, Case::Empty, message);
        if let Some(grant) = grant {
            call.metadata_mut()
                .insert("x-allowed-namespaces", grant.parse().unwrap());
        }
        call
    }

    fn lookup_of(case: Case) -> LookupRequest {
        LookupRequest {
            object_id: "actor-0".to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            namespace: case.body().to_string(),
            ..Default::default()
        }
    }

    fn embedded_id(case: Case) -> String {
        format!("w//{TENANT}::{}@node1", case.embedded())
    }

    /// Runs `call` for every caller and case and checks it against the shared table.
    async fn for_each_caller<F, Fut, T>(call: F)
    where
        F: Fn(Arc<ObjectRegistryServiceImpl>, &'static Caller, Case) -> Fut,
        Fut: std::future::Future<Output = Result<T, Status>>,
        T: std::fmt::Debug,
    {
        for_each_caller_reaching(&[Code::Ok], call).await
    }

    /// Like [`for_each_caller`] for a call that, once past authorization, may also end in one of
    /// `reached` (the registry's own validation, e.g. a body namespace the header contradicts).
    async fn for_each_caller_reaching<F, Fut, T>(reached: &[Code], call: F)
    where
        F: Fn(Arc<ObjectRegistryServiceImpl>, &'static Caller, Case) -> Fut,
        Fut: std::future::Future<Output = Result<T, Status>>,
        T: std::fmt::Debug,
    {
        for caller in CALLERS.iter() {
            for case in Case::ALL {
                let svc = seeded(&[OWN, OTHER], 1).await;
                let label = format!("{} / {case:?}", caller.name);
                assert_outcome(
                    &label,
                    call(svc, caller, case).await,
                    caller.is_denied(case),
                    reached,
                );
            }
        }
    }

    #[tokio::test]
    async fn lookup_follows_the_caller_table_for_the_body_namespace() {
        for_each_caller(|svc, caller, case| async move {
            svc.lookup(request(caller, case, lookup_of(case))).await
        })
        .await;
    }

    #[tokio::test]
    async fn register_follows_the_caller_table_for_the_body_namespace_and_the_object_id() {
        // A wildcard holder naming another namespace than its header passes authorization and is
        // then refused by the registry as contradictory.
        let reached = [Code::Ok, Code::InvalidArgument];
        for_each_caller_reaching(&reached, |svc, caller, case| async move {
            let registration = Some(reg("actor-new", TENANT, case.body()));
            svc.register(request(
                caller,
                case,
                RegisterRequest {
                    registration,
                    ..Default::default()
                },
            ))
            .await
        })
        .await;
        for_each_caller(|svc, caller, case| async move {
            let registration = Some(reg(&embedded_id(case), TENANT, ""));
            svc.register(request(
                caller,
                case,
                RegisterRequest {
                    registration,
                    ..Default::default()
                },
            ))
            .await
        })
        .await;
    }

    #[tokio::test]
    async fn a_tenant_application_row_must_name_this_node() {
        let wildcard = &CALLERS[1];
        let application = |node_id: &str, address: &str| {
            let mut row = reg("app@x", TENANT, OWN);
            row.object_type = ObjectType::ObjectTypeApplication as i32;
            row.node_id = node_id.to_string();
            row.grpc_address = address.to_string();
            row
        };
        let register = |row: ObjectRegistration| async move {
            let svc = seeded(&[OWN], 0).await;
            let message = RegisterRequest {
                registration: Some(row),
                ..Default::default()
            };
            svc.register(request(wildcard, Case::Own, message))
                .await
                .map(drop)
        };
        register(application(OWN_NODE, OWN_NODE_ADDRESS))
            .await
            .unwrap();
        register(application("", OWN_NODE_ADDRESS)).await.unwrap();
        for (node_id, address) in [
            ("node2", OWN_NODE_ADDRESS),
            (OWN_NODE, "http://evil:9"),
            ("", "http://evil:9"),
        ] {
            let refused = register(application(node_id, address)).await.unwrap_err();
            assert_eq!(
                refused.code(),
                Code::PermissionDenied,
                "{node_id} {address}"
            );
        }
    }

    #[tokio::test]
    async fn a_tenant_never_registers_a_node_row() {
        let svc = seeded(&[OWN], 0).await;
        for (node_id, address) in [
            ("", ""),
            (OWN_NODE, OWN_NODE_ADDRESS),
            ("node2", "http://evil:9"),
        ] {
            let mut row = reg("node@x", TENANT, OWN);
            row.object_type = ObjectType::ObjectTypeNode as i32;
            row.node_id = node_id.to_string();
            row.grpc_address = address.to_string();
            let message = RegisterRequest {
                registration: Some(row),
                ..Default::default()
            };
            let refused = svc
                .register(request(&CALLERS[1], Case::Own, message))
                .await
                .unwrap_err();
            assert_eq!(
                refused.code(),
                Code::PermissionDenied,
                "{node_id} {address}"
            );
        }
    }

    #[tokio::test]
    async fn a_tenant_application_row_fails_closed_without_the_node_configuration() {
        let svc = build_service(true, false).await;
        let mut row = reg("app@x", TENANT, OWN);
        row.object_type = ObjectType::ObjectTypeApplication as i32;
        let message = RegisterRequest {
            registration: Some(row),
            ..Default::default()
        };
        let refused = svc
            .register(request(&CALLERS[1], Case::Own, message))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn unregister_and_heartbeat_follow_the_caller_table() {
        for_each_caller(|svc, caller, case| async move {
            let message = UnregisterRequest {
                object_id: embedded_id(case),
                object_type: ObjectType::ObjectTypeActor as i32,
                namespace: case.body().to_string(),
                ..Default::default()
            };
            svc.unregister(request(caller, case, message)).await
        })
        .await;
        for_each_caller(|svc, caller, case| async move {
            let message = HeartbeatRequest {
                object_id: "actor-0".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                namespace: case.body().to_string(),
                ..Default::default()
            };
            svc.heartbeat(request(caller, case, message)).await
        })
        .await;
    }

    #[tokio::test]
    async fn a_batch_heartbeat_is_refused_whole_and_changes_nothing() {
        let svc = seeded(&[OWN, OTHER], 1).await;
        let own = RequestContext::new_without_auth(TENANT.to_string(), OWN.to_string());
        let mut degraded = reg("actor-0", TENANT, OWN);
        degraded.health_status =
            plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusDegraded as i32;
        svc.registry.register(&own, degraded).await.unwrap();
        let entry = |ns: &str| HeartbeatRequest {
            object_id: "actor-0".to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            namespace: ns.to_string(),
            ..Default::default()
        };
        let batch = |namespaces: &[&str]| BatchHeartbeatRequest {
            heartbeats: namespaces.iter().map(|ns| entry(ns)).collect(),
            ..Default::default()
        };
        let health = |svc: &ObjectRegistryServiceImpl| {
            let (registry, own) = (svc.registry.clone(), own.clone());
            async move {
                let found = registry
                    .lookup(&own, "actor-0", Some(ObjectType::ObjectTypeActor))
                    .await;
                found.unwrap().unwrap().health_status
            }
        };
        let restricted = &CALLERS[0];

        let refused = svc
            .batch_heartbeat(request(restricted, Case::Own, batch(&[OWN, OTHER])))
            .await;
        assert_outcome("refused batch", refused, true, &[]);
        assert_eq!(
            health(&svc).await,
            plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusDegraded as i32,
            "the permitted entry of a refused batch was not applied"
        );

        let accepted = svc
            .batch_heartbeat(request(restricted, Case::Own, batch(&[OWN])))
            .await
            .unwrap();
        assert_eq!(accepted.into_inner().success_count, 1);
        assert_eq!(
            health(&svc).await,
            plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusHealthy as i32
        );
    }

    #[tokio::test]
    async fn a_refused_register_stores_nothing_and_answers_like_a_missing_target() {
        let svc = seeded(&[OTHER], 1).await;
        let restricted = &CALLERS[0];
        let registered = svc
            .register(request(
                restricted,
                Case::Other,
                RegisterRequest {
                    registration: Some(reg("fresh", TENANT, OTHER)),
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(registered.message(), denied_message());
        let other = RequestContext::new_without_auth(TENANT.to_string(), OTHER.to_string());
        let stored = svc
            .registry
            .lookup(&other, "fresh", Some(ObjectType::ObjectTypeActor))
            .await;
        assert!(stored.unwrap().is_none());

        // The registry holds actor-0 in OTHER, not "ghost": the refusal is the same for both.
        let mut existing = lookup_of(Case::Other);
        let mut missing = lookup_of(Case::Other);
        existing.object_id = "actor-0".to_string();
        missing.object_id = "ghost".to_string();
        let a = svc
            .lookup(request(restricted, Case::Other, existing))
            .await
            .unwrap_err();
        let b = svc
            .lookup(request(restricted, Case::Other, missing))
            .await
            .unwrap_err();
        assert_eq!((a.code(), a.message()), (b.code(), b.message()));
        assert_eq!(a.code(), Code::PermissionDenied);
    }

    async fn discover_all(
        svc: &ObjectRegistryServiceImpl,
        caller: &Caller,
        grant: Option<&str>,
        page_size: i32,
    ) -> Vec<DiscoverResponse> {
        let mut pages = Vec::new();
        let mut token = String::new();
        loop {
            let message = DiscoverRequest {
                object_type: ObjectType::ObjectTypeActor as i32,
                page_size,
                page_token: token.clone(),
                ..Default::default()
            };
            let page = svc
                .discover(unscoped(caller, grant, message))
                .await
                .unwrap()
                .into_inner();
            token = page.next_page_token.clone();
            let more = page.has_more;
            pages.push(page);
            if !more {
                return pages;
            }
        }
    }

    fn page_ids(pages: &[DiscoverResponse]) -> Vec<(String, String)> {
        pages
            .iter()
            .flat_map(|p| {
                p.registrations
                    .iter()
                    .map(|r| (r.namespace.clone(), r.object_id.clone()))
            })
            .collect()
    }

    #[tokio::test]
    async fn a_restricted_discover_returns_only_allowed_rows_with_exact_pages() {
        let svc = seeded(&["ns-a", "ns-b", "ns-c"], 3).await;
        let restricted = &CALLERS[0];

        let pages = discover_all(&svc, restricted, Some("ns-a,ns-c"), 2).await;

        let sizes: Vec<_> = pages
            .iter()
            .map(|p| (p.registrations.len(), p.has_more))
            .collect();
        assert_eq!(
            sizes,
            [(2, true), (2, true), (2, false)],
            "ns-b rows never shorten a page"
        );
        let ids = page_ids(&pages);
        assert_eq!(ids.len(), 6);
        assert!(
            ids.iter().all(|(ns, _)| ns == "ns-a" || ns == "ns-c"),
            "{ids:?}"
        );
    }

    #[tokio::test]
    async fn discover_without_a_namespace_shows_each_caller_its_own_set() {
        let namespaces = ["ns-a", "ns-b", "ns-c"];
        let svc = seeded(&namespaces, 3).await;
        for caller in CALLERS.iter() {
            let pages = discover_all(&svc, caller, None, 100).await;

            let mut shown: Vec<String> = page_ids(&pages).into_iter().map(|(ns, _)| ns).collect();
            assert_eq!(
                shown.len(),
                3 * caller.visible(&namespaces).len(),
                "{}",
                caller.name
            );
            shown.sort_unstable();
            shown.dedup();
            assert_eq!(shown, caller.visible(&namespaces), "{}", caller.name);
        }
    }

    #[tokio::test]
    async fn list_object_types_counts_only_the_allowed_namespaces() {
        let namespaces = ["ns-a", "ns-b", "ns-c"];
        let svc = seeded(&namespaces, 3).await;
        let count = |caller: &'static Caller, grant: Option<&'static str>| {
            let svc = svc.clone();
            async move {
                let call = unscoped(caller, grant, ListObjectTypesRequest::default());
                svc.list_object_types(call)
                    .await
                    .unwrap()
                    .into_inner()
                    .total_count
            }
        };
        assert_eq!(count(&CALLERS[0], Some("ns-a,ns-c")).await, 6);
        for caller in CALLERS.iter() {
            let expected = 3 * caller.visible(&namespaces).len() as i64;
            assert_eq!(count(caller, None).await, expected, "{}", caller.name);
        }
        // A named namespace outside the grant is refused, not filtered.
        let named = request(
            &CALLERS[0],
            Case::Own,
            ListObjectTypesRequest {
                namespace: OTHER.to_string(),
                ..Default::default()
            },
        );
        assert_outcome("named", svc.list_object_types(named).await, true, &[]);
    }

    // ---- Remaining entry points and scopes ----

    fn discover_in(namespace: &str) -> DiscoverRequest {
        DiscoverRequest {
            object_type: ObjectType::ObjectTypeActor as i32,
            namespace: namespace.to_string(),
            page_size: 100,
            ..Default::default()
        }
    }

    fn namespaces_of(page: &DiscoverResponse) -> Vec<String> {
        let mut namespaces: Vec<String> = page
            .registrations
            .iter()
            .map(|r| r.namespace.clone())
            .collect();
        namespaces.sort();
        namespaces
    }

    #[tokio::test]
    async fn discover_with_a_named_namespace_authorizes_the_body_and_the_header() {
        let svc = seeded(&[OWN, OTHER], 2).await;
        let (restricted, wildcard) = (&CALLERS[0], &CALLERS[1]);

        // Own namespace in the body: its rows only.
        let own = svc
            .discover(request(restricted, Case::Own, discover_in(OWN)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(namespaces_of(&own), [OWN, OWN]);

        // A body namespace outside the grant is refused even though the header names an allowed
        // one (refused, not silently re-routed).
        let other = svc
            .discover(request(restricted, Case::Own, discover_in(OTHER)))
            .await;
        assert_outcome("body other", other, true, &[]);

        // A header outside the grant is refused as well.
        let header = svc
            .discover(sent_in(restricted, OTHER, discover_in("")))
            .await;
        assert_outcome("header other", header, true, &[]);

        // A caller that reaches both: the header wins over the body, so the rows are the header's.
        let routed = svc
            .discover(request(wildcard, Case::Other, discover_in(OTHER)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            namespaces_of(&routed),
            [OWN, OWN],
            "header {OWN}, body {OTHER}"
        );
    }

    /// `message` sent by `caller` with the `x-namespace` header `namespace` ("" = none).
    fn sent_in<T>(caller: &Caller, namespace: &str, message: T) -> Request<T> {
        plexspaces_actor::namespace_test_callers::request_in(caller, namespace, message)
    }

    #[tokio::test]
    async fn lookup_and_heartbeat_follow_the_caller_table_for_an_embedded_id() {
        for_each_caller(|svc, caller, case| async move {
            let message = LookupRequest {
                object_id: embedded_id(case),
                object_type: ObjectType::ObjectTypeActor as i32,
                ..Default::default()
            };
            svc.lookup(request(caller, case, message)).await
        })
        .await;
        for_each_caller(|svc, caller, case| async move {
            let message = HeartbeatRequest {
                object_id: embedded_id(case),
                object_type: ObjectType::ObjectTypeActor as i32,
                ..Default::default()
            };
            svc.heartbeat(request(caller, case, message)).await
        })
        .await;
    }

    #[tokio::test]
    async fn unregister_refuses_the_body_namespace_and_the_embedded_id_separately() {
        let svc = seeded(&[OWN, OTHER], 1).await;
        let restricted = &CALLERS[0];
        let unregister = |body: &str, embedded: &str| UnregisterRequest {
            object_id: format!("w//{TENANT}::{embedded}@node1"),
            object_type: ObjectType::ObjectTypeActor as i32,
            namespace: body.to_string(),
            ..Default::default()
        };
        // Each of the two names alone is enough to refuse.
        for (body, embedded) in [(OWN, OTHER), (OTHER, OWN), (OTHER, OTHER)] {
            let result = svc
                .unregister(request(restricted, Case::Own, unregister(body, embedded)))
                .await;
            assert_outcome(&format!("body {body}, id {embedded}"), result, true, &[]);
        }
        let allowed = svc
            .unregister(request(restricted, Case::Own, unregister(OWN, OWN)))
            .await;
        assert_outcome("both own", allowed, false, &[Code::Ok]);
    }

    #[tokio::test]
    async fn lookup_by_alias_follows_the_caller_table() {
        for_each_caller(|svc, caller, case| async move {
            let message = LookupRequest {
                alias: alias_of(case.embedded(), 0),
                namespace: case.body().to_string(),
                ..Default::default()
            };
            svc.lookup(request(caller, case, message)).await
        })
        .await;
    }

    #[tokio::test]
    async fn lookup_by_alias_finds_a_real_alias_of_the_callers_own_namespace_only() {
        let svc = seeded(&[OWN, OTHER], 1).await;
        let restricted = &CALLERS[0];

        let own = svc
            .lookup(request(
                restricted,
                Case::Own,
                LookupRequest {
                    alias: alias_of(OWN, 0),
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(own.found);
        let registration = own.registration.unwrap();
        assert_eq!(
            (
                registration.namespace.as_str(),
                registration.object_id.as_str()
            ),
            (OWN, "actor-0")
        );

        // The alias exists, but in a namespace the caller's context does not work in: it reads
        // as absent, and naming that namespace is refused instead.
        let foreign = LookupRequest {
            alias: alias_of(OTHER, 0),
            ..Default::default()
        };
        let absent = svc
            .lookup(request(restricted, Case::Own, foreign))
            .await
            .unwrap()
            .into_inner();
        assert!(!absent.found);
        let named = LookupRequest {
            alias: alias_of(OTHER, 0),
            namespace: OTHER.to_string(),
            ..Default::default()
        };
        assert_outcome(
            "alias of other",
            svc.lookup(request(restricted, Case::Own, named)).await,
            true,
            &[],
        );
    }

    #[tokio::test]
    async fn the_system_scope_has_no_wire_form_at_the_registry() {
        let svc = seeded(&[OWN], 1).await;
        // An admin without a tenant is what the system scope looks like in metadata; the layer
        // only grants it to an internal node call, and this service reads no such proof.
        let mut call = Request::new(lookup_of(Case::Own));
        call.extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(true));
        call.metadata_mut()
            .insert("x-admin", "true".parse().unwrap());
        let status = svc.lookup(call).await.unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated);
    }

    #[tokio::test]
    async fn without_authentication_a_body_tenant_and_namespace_select_the_scope() {
        let svc = make_service().await;
        for (tenant, ns) in [("t1", "ns-a"), ("t1", "ns-b"), ("t2", "ns-a")] {
            let registration = Some(reg("actor-0", tenant, ns));
            svc.register(Request::new(RegisterRequest {
                registration,
                ..Default::default()
            }))
            .await
            .unwrap();
        }
        let discover = |tenant: &str, ns: &str| {
            let mut message = discover_in(ns);
            message.tenant_id = tenant.to_string();
            Request::new(message)
        };

        let all_of_t1 = svc.discover(discover("t1", "")).await.unwrap().into_inner();
        assert_eq!(namespaces_of(&all_of_t1), ["ns-a", "ns-b"]);
        let one = svc
            .discover(discover("t1", "ns-b"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(namespaces_of(&one), ["ns-b"]);
        let t2 = svc.discover(discover("t2", "")).await.unwrap().into_inner();
        assert_eq!(namespaces_of(&t2), ["ns-a"]);

        // A layer that is switched off marks the request the same way.
        let mut marked = discover("t2", "");
        marked
            .extensions_mut()
            .insert(plexspaces_actor::AuthLayerApplied::new(false));
        assert_eq!(
            namespaces_of(&svc.discover(marked).await.unwrap().into_inner()),
            ["ns-a"]
        );
    }

    #[tokio::test]
    async fn an_admin_of_another_tenant_sees_and_changes_nothing_of_this_one() {
        let svc = seeded(&[OWN], 2).await;
        /// A tenant admin of another tenant than the seeded one.
        fn foreign_admin<T>(message: T) -> Request<T> {
            let mut call = request(&CALLERS[2], Case::Empty, message);
            call.metadata_mut()
                .insert("x-tenant-id", "t-other".parse().unwrap());
            call
        }

        let found = svc
            .lookup(foreign_admin(lookup_of(Case::Own)))
            .await
            .unwrap()
            .into_inner();
        assert!(!found.found, "the object of another tenant reads as absent");
        let listed = svc
            .discover(foreign_admin(discover_in("")))
            .await
            .unwrap()
            .into_inner();
        assert!(listed.registrations.is_empty());

        let unregistered = svc
            .unregister(foreign_admin(UnregisterRequest {
                object_id: "actor-0".to_string(),
                object_type: ObjectType::ObjectTypeActor as i32,
                namespace: OWN.to_string(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!unregistered.unregistered);
        let own = RequestContext::new_without_auth(TENANT.to_string(), OWN.to_string());
        let still = svc
            .registry
            .lookup(&own, "actor-0", Some(ObjectType::ObjectTypeActor))
            .await;
        assert!(still.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_body_tenant_never_overrides_the_token_when_authentication_is_on() {
        let svc = seeded(&[OWN], 1).await;
        let restricted = &CALLERS[0];

        // The token's tenant wins over the body's.
        let mut lookup = lookup_of(Case::Own);
        lookup.tenant_id = "t-other".to_string();
        let found = svc
            .lookup(request(restricted, Case::Own, lookup))
            .await
            .unwrap()
            .into_inner();
        assert!(found.found);

        // A registration naming another tenant is invalid input and stores nothing.
        let status = svc
            .register(request(
                restricted,
                Case::Own,
                RegisterRequest {
                    registration: Some(reg("fresh", "t-other", OWN)),
                    ..Default::default()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);
        let own = RequestContext::new_without_auth(TENANT.to_string(), OWN.to_string());
        let stored = svc
            .registry
            .lookup(&own, "fresh", Some(ObjectType::ObjectTypeActor))
            .await;
        assert!(stored.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_grant_with_several_entries_reaches_each_and_only_those() {
        let svc = seeded(&["ns-a", "ns-b", "ns-c"], 1).await;
        let restricted = &CALLERS[0];
        let with_grant = |namespace: &str, body: &str| {
            let mut call = sent_in(
                restricted,
                namespace,
                LookupRequest {
                    namespace: body.to_string(),
                    ..lookup_of(Case::Own)
                },
            );
            call.metadata_mut()
                .insert("x-allowed-namespaces", "ns-a,ns-c".parse().unwrap());
            call
        };

        for reached in ["ns-a", "ns-c"] {
            let found = svc
                .lookup(with_grant(reached, ""))
                .await
                .unwrap()
                .into_inner();
            assert!(found.found, "{reached}");
        }
        assert_outcome(
            "header ns-b",
            svc.lookup(with_grant("ns-b", "")).await,
            true,
            &[],
        );
        assert_outcome(
            "body ns-b",
            svc.lookup(with_grant("ns-a", "ns-b")).await,
            true,
            &[],
        );
        assert_outcome(
            "no namespace",
            svc.lookup(with_grant("", "")).await,
            true,
            &[],
        );
    }

    #[tokio::test]
    async fn an_id_that_is_not_a_canonical_actor_id_names_no_namespace() {
        let svc = seeded(&[OWN], 0).await;
        let restricted = &CALLERS[0];
        let id = "worker@host";
        let registered = svc
            .register(request(
                restricted,
                Case::Own,
                RegisterRequest {
                    registration: Some(reg(id, TENANT, "")),
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(registered.created);

        let point = |id: &str| (id.to_string(), ObjectType::ObjectTypeActor as i32);
        let (object_id, object_type) = point(id);
        let found = svc
            .lookup(request(
                restricted,
                Case::Own,
                LookupRequest {
                    object_id: object_id.clone(),
                    object_type,
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(found.found);
        let beat = svc
            .heartbeat(request(
                restricted,
                Case::Own,
                HeartbeatRequest {
                    object_id: object_id.clone(),
                    object_type,
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(beat.accepted);
        let removed = svc
            .unregister(request(
                restricted,
                Case::Own,
                UnregisterRequest {
                    object_id,
                    object_type,
                    ..Default::default()
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(removed.unregistered);
    }

    #[tokio::test]
    async fn a_page_token_reused_under_another_grant_never_shows_rows_outside_that_grant() {
        let svc = seeded(&["ns-a", "ns-b", "ns-c"], 3).await;
        let (restricted, wildcard) = (&CALLERS[0], &CALLERS[1]);
        let page = |caller: &'static Caller, grant: Option<&'static str>, token: String| {
            let svc = svc.clone();
            async move {
                let message = DiscoverRequest {
                    object_type: ObjectType::ObjectTypeActor as i32,
                    page_size: 100,
                    page_token: token,
                    ..Default::default()
                };
                svc.discover(unscoped(caller, grant, message))
                    .await
                    .unwrap()
                    .into_inner()
            }
        };

        // The cursor of a wildcard caller's first page stops inside ns-a.
        let first = {
            let message = DiscoverRequest {
                object_type: ObjectType::ObjectTypeActor as i32,
                page_size: 2,
                ..Default::default()
            };
            svc.discover(unscoped(wildcard, None, message))
                .await
                .unwrap()
                .into_inner()
        };
        assert_eq!(first.registrations.len(), 2);

        // A token holding only ns-b and a token holding nothing, each reusing it.
        let narrow = page(restricted, Some("ns-b"), first.next_page_token.clone()).await;
        assert_eq!(namespaces_of(&narrow), ["ns-b", "ns-b", "ns-b"]);
        let nothing = page(&CALLERS[3], None, first.next_page_token.clone()).await;
        assert!(nothing.registrations.is_empty());

        // And the other way: a restricted caller's token continues for a caller that reaches more.
        let restricted_first = {
            let message = DiscoverRequest {
                object_type: ObjectType::ObjectTypeActor as i32,
                page_size: 2,
                ..Default::default()
            };
            svc.discover(unscoped(restricted, Some("ns-a,ns-c"), message))
                .await
                .unwrap()
                .into_inner()
        };
        let continued = page(restricted, Some("ns-b"), restricted_first.next_page_token).await;
        assert_eq!(namespaces_of(&continued), ["ns-b", "ns-b", "ns-b"]);
    }
}
