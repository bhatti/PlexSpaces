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

//! Registration, lookup, discovery and removal of registry objects.

use super::alias::AliasLruCache;
use super::error::ObjectRegistryError;
use super::metrics::{observe, observe_with, Operation, Outcome};
use super::repository::{DiscoverFilter, ObjectRegistryRepository};
use crate::{DiscoverOptions, MAX_KEY_FIELD_LEN};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::instrument;

/// Capacity of the in-process alias cache.
const ALIAS_CACHE_CAPACITY: usize = 10_000;

/// Time-to-live of an alias cache entry. Shorter than the discovery cache because placement
/// decisions need fresher data.
const ALIAS_CACHE_TTL: Duration = Duration::from_secs(30);

/// Rejects the unspecified object type: ids are unique per type, so a type is required.
fn require_object_type(object_type: &ObjectType) -> Result<(), ObjectRegistryError> {
    if *object_type == ObjectType::ObjectTypeUnspecified {
        return Err(ObjectRegistryError::InvalidInput(
            "object_type is required".to_string(),
        ));
    }
    Ok(())
}

/// Unified registry for actors, tuplespaces, services, nodes, workflows and applications.
///
/// ## Purpose
/// Central registration and discovery of distributed objects, persisted through an
/// [`ObjectRegistryRepository`].
///
/// ## Architecture Context
/// Implements the [`ObjectRegistry`](crate::ObjectRegistry) trait that the rest of the
/// framework consumes through the service locator. Every operation is scoped to the tenant
/// and namespace of the caller's `RequestContext`. Only the system scope (an admin context with no
/// tenant, built by node-internal code and never from request headers or claims) reads across
/// tenants; an admin of one tenant is confined to it.
///
/// ## Design
/// - Indexed columns serve queries by type, node, health and heartbeat; the full
///   registration is kept as a blob.
/// - A per-process alias cache (see `ALIAS_CACHE_TTL` and `ALIAS_CACHE_CAPACITY`) short-circuits the hot
///   unique-placement check; every write that changes an alias evicts its entry.
/// - Each operation increments `plexspaces_object_registry_operations_total`.
///
/// ## Examples
/// ```rust,no_run
/// # use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
/// # use std::sync::Arc;
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let clock = Arc::new(plexspaces_common::SystemClock);
/// let repo = Arc::new(SqliteObjectRegistryRepository::new(":memory:", clock).await?);
/// let registry = ObjectRegistryImpl::new(repo);
/// # Ok(())
/// # }
/// ```
pub struct ObjectRegistryImpl {
    pub(super) repository: Arc<dyn ObjectRegistryRepository>,
    pub(super) alias_cache: RwLock<AliasLruCache>,
}

impl std::fmt::Debug for ObjectRegistryImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectRegistryImpl")
            .field("repository", &self.repository)
            .finish_non_exhaustive()
    }
}

impl ObjectRegistryImpl {
    /// Creates a registry backed by `repository`.
    ///
    /// Decision: the registry owns no clock; it reads time through
    /// [`ObjectRegistryRepository::clock`]. The registry stamps heartbeats and the repository
    /// judges their staleness, so one clock owned by the repository makes a mismatch
    /// impossible by construction. Rejected: a second constructor argument (two clocks that
    /// must be kept equal by every caller) and a default clock hidden in the constructor.
    pub fn new(repository: Arc<dyn ObjectRegistryRepository>) -> Self {
        Self {
            repository,
            alias_cache: RwLock::new(AliasLruCache::new(ALIAS_CACHE_CAPACITY, ALIAS_CACHE_TTL)),
        }
    }

    /// Current time in epoch milliseconds, from the repository's clock.
    pub(super) fn now_ms(&self) -> i64 {
        self.repository.clock().now_ms()
    }

    /// Registers an object, replacing any registration with the same id (upsert).
    ///
    /// The registration's tenant and namespace are taken from `ctx`; if the registration
    /// already carries different values it is rejected.
    ///
    /// ## Errors
    /// - [`ObjectRegistryError::InvalidInput`]: missing `object_id`/`grpc_address`, an
    ///   `object_id`, tenant or namespace longer than [`MAX_KEY_FIELD_LEN`] bytes, tenant or
    ///   namespace mismatch, or a node id already registered to another node object
    /// - [`ObjectRegistryError::StorageError`]: repository failure
    ///
    /// ## Examples
    /// ```rust,no_run
    /// # use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    /// # use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    /// # use plexspaces_common::{RequestContext, RequestContextExt};
    /// # use std::sync::Arc;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let clock = Arc::new(plexspaces_common::SystemClock);
    /// # let repo = Arc::new(SqliteObjectRegistryRepository::new(":memory:", clock).await?);
    /// # let registry = ObjectRegistryImpl::new(repo);
    /// let ctx = RequestContext::new_without_auth("default".to_string(), "production".to_string());
    /// let registration = ObjectRegistration {
    ///     object_id: "counter@node1".to_string(),
    ///     object_type: ObjectType::ObjectTypeActor as i32,
    ///     grpc_address: "http://node1:8000".to_string(),
    ///     ..Default::default()
    /// };
    /// registry.register(&ctx, registration).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[instrument(skip(self, ctx, registration), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %registration.object_id))]
    pub async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), ObjectRegistryError> {
        observe(ctx, Operation::Register, self.store_registration(ctx, registration)).await
    }

    /// Validates, stamps and persists `registration`; shared by `register` and
    /// `register_with_unique_alias` so the latter is counted once.
    pub(super) async fn store_registration(
        &self,
        ctx: &RequestContext,
        mut registration: ObjectRegistration,
    ) -> Result<(), ObjectRegistryError> {
        Self::scope_registration(ctx, &mut registration)?;
        self.ensure_node_id_unused(ctx, &registration).await?;

        let now_ms = self.now_ms();
        registration.created_at = Some(prost_types::Timestamp {
            seconds: now_ms.div_euclid(1000),
            nanos: (now_ms.rem_euclid(1000) * 1_000_000) as i32,
        });
        registration.updated_at = registration.created_at;

        self.repository.put(ctx, &registration).await?;
        self.evict_alias(ctx, &registration.alias).await;
        Ok(())
    }

    /// Checks required fields and stamps the caller's tenant and namespace.
    fn scope_registration(
        ctx: &RequestContext,
        registration: &mut ObjectRegistration,
    ) -> Result<(), ObjectRegistryError> {
        if registration.object_id.is_empty() {
            return Err(ObjectRegistryError::InvalidInput(
                "object_id is required".to_string(),
            ));
        }
        if registration.grpc_address.is_empty() {
            return Err(ObjectRegistryError::InvalidInput(
                "grpc_address is required".to_string(),
            ));
        }
        // Only the system scope writes the node table (docs/security.md, "Thin node registration").
        if registration.object_type == ObjectType::ObjectTypeNode as i32 && !ctx.is_system_admin() {
            return Err(ObjectRegistryError::InvalidInput(
                "a node row is registered by the system scope only".to_string(),
            ));
        }

        // Page tokens carry the whole key and are bounded by these lengths.
        let (tenant_id, namespace) = (ctx.tenant_id(), ctx.namespace());
        for (field, value) in [
            ("object_id", registration.object_id.as_str()),
            ("tenant_id", tenant_id),
            ("namespace", namespace),
        ] {
            if value.len() > MAX_KEY_FIELD_LEN {
                return Err(ObjectRegistryError::InvalidInput(format!(
                    "{field} is longer than {MAX_KEY_FIELD_LEN} bytes"
                )));
            }
            // NUL separates the fields of a page token, so no key field may contain it.
            if value.contains('\0') {
                return Err(ObjectRegistryError::InvalidInput(format!(
                    "{field} must not contain NUL"
                )));
            }
        }
        if !registration.tenant_id.is_empty() && registration.tenant_id != tenant_id {
            return Err(ObjectRegistryError::InvalidInput(format!(
                "registration.tenant_id '{}' does not match RequestContext tenant_id '{}'",
                registration.tenant_id, tenant_id
            )));
        }
        if !registration.namespace.is_empty() && registration.namespace != namespace {
            return Err(ObjectRegistryError::InvalidInput(format!(
                "registration.namespace '{}' does not match RequestContext namespace '{}'",
                registration.namespace, namespace
            )));
        }
        registration.tenant_id = tenant_id.to_string();
        registration.namespace = namespace.to_string();
        Ok(())
    }

    /// Rejects a node registration whose `node_id` already belongs to a different node object.
    async fn ensure_node_id_unused(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> Result<(), ObjectRegistryError> {
        if registration.object_type != ObjectType::ObjectTypeNode as i32
            || registration.node_id.is_empty()
        {
            return Ok(());
        }
        let filter = DiscoverFilter {
            object_type: Some(ObjectType::ObjectTypeNode),
            node_id: Some(registration.node_id.clone()),
            ..Default::default()
        };
        let existing = self.repository.discover(ctx, &filter, 0, 2).await?;
        if existing.iter().any(|item| item.object_id != registration.object_id) {
            return Err(ObjectRegistryError::InvalidInput(format!(
                "node_id '{}' is already registered to a different node object",
                registration.node_id
            )));
        }
        Ok(())
    }

    /// Removes an object of `object_type`.
    ///
    /// ## Errors
    /// - [`ObjectRegistryError::InvalidInput`]: `object_type` is unspecified
    /// - [`ObjectRegistryError::ObjectNotFound`]: the object does not exist
    /// - [`ObjectRegistryError::StorageError`]: repository failure
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    pub async fn unregister(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), ObjectRegistryError> {
        observe(ctx, Operation::Unregister, async {
            require_object_type(&object_type)?;
            // Fetch first so the alias cache entry can be evicted.
            let existing = self
                .repository
                .get(ctx, object_type.clone(), object_id)
                .await?
                .ok_or_else(|| {
                    ObjectRegistryError::ObjectNotFound(format!(
                        "Object '{}' not found in tenant '{}', namespace '{}'",
                        object_id,
                        ctx.tenant_id(),
                        ctx.namespace()
                    ))
                })?;
            self.repository.delete(ctx, object_type, object_id).await?;
            self.evict_alias(ctx, &existing.alias).await;
            Ok(())
        })
        .await
    }

    /// Looks up an object of `object_type` by id in the scope of `ctx`; `Ok(None)` when it does
    /// not exist there. Ids are unique per object type, so a node and an actor with the same
    /// id are different objects.
    ///
    /// ## Errors
    /// - [`ObjectRegistryError::InvalidInput`]: `object_type` is unspecified
    /// - [`ObjectRegistryError::StorageError`]: repository failure
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    pub async fn lookup(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, ObjectRegistryError> {
        observe_with(
            ctx,
            Operation::Lookup,
            |found| found.as_ref().map_or(Outcome::NotFound, |_| Outcome::Ok),
            async {
                require_object_type(&object_type)?;
                Ok(self.repository.get(ctx, object_type, object_id).await?)
            },
        )
        .await
    }

    /// Discovers objects matching `opts` in the scope of `ctx`. Only the system scope
    /// (`is_system_admin`: an admin with no tenant, set by node-internal code and never derived
    /// from a request) sees every tenant; a tenant admin sees its own tenant.
    ///
    /// With `opts.cursor` the page is ordered by registry key and starts strictly after the
    /// cursor (build the next one with [`DiscoverCursor::after`](crate::DiscoverCursor::after)
    /// on the last entry), so entries whose health changes between pages are neither skipped
    /// nor repeated. Without it, `opts.offset` pages by creation time.
    ///
    /// ## Errors
    /// - [`ObjectRegistryError::InvalidInput`]: the cursor belongs to another tenant or
    ///   namespace than `ctx`, or is combined with a non-zero offset
    /// - [`ObjectRegistryError::StorageError`]: repository failure
    ///
    /// ## Performance
    /// O(log n + k) using indexed columns for filtering.
    #[instrument(skip(self, ctx, opts), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_type = ?opts.object_type, offset = %opts.offset, limit = %opts.limit))]
    pub async fn discover(
        &self,
        ctx: &RequestContext,
        opts: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, ObjectRegistryError> {
        observe(ctx, Operation::Discover, async {
            let filter = DiscoverFilter {
                object_type: opts.object_type,
                object_category: opts.object_category,
                node_id: opts.node_id,
                grpc_address_key: opts.grpc_address_key,
                namespaces: opts.namespaces,
                health_status: opts.health_status,
                health_statuses: opts.health_statuses,
                labels: opts.labels,
                capabilities: opts.capabilities,
                cursor: opts.cursor,
                ..Default::default()
            };
            // The repository applies the tenant scope in its query, before offset and limit, so
            // a page is never shortened by other tenants' rows.
            Ok(self
                .repository
                .discover(ctx, &filter, opts.offset, opts.limit)
                .await?)
        })
        .await
    }

    /// Counts objects, optionally of one type.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_type = ?object_type))]
    pub async fn count(
        &self,
        ctx: &RequestContext,
        object_type: Option<ObjectType>,
    ) -> Result<usize, ObjectRegistryError> {
        observe(ctx, Operation::Count, async {
            let filter = DiscoverFilter {
                object_type,
                ..Default::default()
            };
            Ok(self.repository.count(ctx, &filter).await?)
        })
        .await
    }

    /// Lists distinct tenant ids that have registrations of `object_type`.
    ///
    /// Lets callers discover tenants from the registry itself rather than from dashboard
    /// projections.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_type = ?object_type))]
    pub async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<String>, ObjectRegistryError> {
        observe(ctx, Operation::ListTenants, async {
            Ok(self
                .repository
                .list_tenant_ids_by_object_type(ctx, object_type, offset, limit)
                .await?)
        })
        .await
    }

    /// Counts distinct tenant ids that have registrations of `object_type`.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_type = ?object_type))]
    pub async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> Result<usize, ObjectRegistryError> {
        observe(ctx, Operation::CountTenants, async {
            Ok(self
                .repository
                .count_tenant_ids_by_object_type(ctx, object_type)
                .await?)
        })
        .await
    }
}
