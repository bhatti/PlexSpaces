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

//! The name-keyed service registry and the helpers over its well-known entries.

use super::{ServiceName, ServiceStorage, ServiceLocatorImpl};
use plexspaces_actor::facet_service_wrapper::{
    FacetManagerServiceWrapper, FacetRegistryServiceWrapper,
};
use plexspaces_actor::{ActorRegistry, Service, VirtualActorManager};
use plexspaces_common::ServiceNameExt;
use std::sync::Arc;

impl ServiceLocatorImpl {
    /// Register a service by name
    ///
    /// ## Arguments
    /// * `service_name` - String name for the service (must match when retrieving)
    /// * `service` - Service to register (must implement `Service` trait)
    ///
    /// ## TypeId Consistency Requirement
    /// **IMPORTANT**: Services must be registered and retrieved using the **same import path**
    /// to ensure TypeId consistency. See `get_service_by_name()` documentation for details.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor_registry = Arc::new(ActorRegistry::new(node_id, object_registry, metric_scope_admission));
    /// service_locator.register_service_by_name("ActorRegistry", actor_registry).await;
    /// ```
    pub async fn register_service_by_name<T: Service + 'static>(
        &self,
        service_name: impl Into<String>,
        service: Arc<T>,
    ) {
        let name = service_name.into();
        let mut services = self.services.write().await;
        // Store with type name information for TypeId-independent extraction
        // Note: The standard downcast method still uses TypeId, so import paths must be consistent
        let storage = ServiceStorage::new(service);
        services.insert(name, storage);
    }

    /// Register a service using its default service name
    ///
    /// ## Arguments
    /// * `service` - Service to register (must implement `Service` trait)
    ///
    /// ## Note
    /// Uses the service's `service_name()` method to determine the registration name.
    /// For explicit control, use `register_service_by_name()` instead.
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor_registry = Arc::new(ActorRegistry::new(node_id, object_registry, metric_scope_admission));
    /// service_locator.register_service(actor_registry).await;
    /// ```
    pub async fn register_service<T: Service + 'static>(&self, service: Arc<T>) {
        let service_name = service.service_name();
        self.register_service_by_name(service_name, service).await;
    }

    /// Get a registered service by name
    ///
    /// ## Arguments
    /// * `service_name` - String name of the service to retrieve
    /// * Type parameter `T` - Service type to retrieve
    ///
    /// ## Returns
    /// `Some(Arc<T>)` if service is registered with the given name, `None` otherwise
    ///
    /// ## TypeId Consistency Requirement
    /// **IMPORTANT**: Services must be registered and retrieved using the **same import path**
    /// to ensure TypeId consistency. Rust's `TypeId` can differ for the same type when accessed
    /// through different import paths (e.g., `crate::T` vs `external_crate::T`), even though
    /// they resolve to the same concrete type.
    ///
    /// The ServiceLocator uses string-based registration (bypassing TypeId for lookup) and type
    /// name verification (bypassing TypeId for verification), but the final extraction uses the
    /// standard `downcast` method which requires TypeId matching.
    ///
    /// **Best Practice**:
    /// - Use the external crate name (e.g., `plexspaces_actor::ActorFactoryImpl`) when possible
    /// - Avoid using `crate::` from within the defining crate when registering/retrieving services
    /// - If you must use `crate::`, ensure the registration also uses `crate::` (only possible within the same crate)
    ///
    /// **Example**:
    /// ```rust,ignore
    /// // ✅ Correct: Use helper methods for common services
    /// let factory: Arc<dyn ActorFactory> = plexspaces_actor::get_actor_factory(&service_locator).await?;
    /// let registry: Arc<ActorRegistry> = service_locator.actor_registry().await?;
    ///
    /// // For less common services, use get_service_by_name with ServiceName constants
    /// use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
    /// service_locator.register_service_by_name(ServiceName::ServiceNameActorFactoryImpl.as_str(), factory).await;
    /// let factory: Arc<ActorFactoryImpl> = service_locator.get_service_by_name(ServiceName::ServiceNameActorFactoryImpl.as_str()).await?;
    ///
    /// // ⚠️ May fail: Different import paths (TypeId mismatch)
    /// // Registration uses external crate name, retrieval uses crate::
    /// use plexspaces_actor::actor_factory_impl::ActorFactoryImpl; // Registration
    /// use crate::actor_factory_impl::ActorFactoryImpl; // Retrieval - TypeId may differ!
    /// ```
    ///
    /// ## Example
    /// ```rust,ignore
    /// let actor_registry: Arc<ActorRegistry> = service_locator.get_service_by_name("ActorRegistry").await
    ///     .ok_or("ActorRegistry not registered")?;
    /// ```
    pub async fn get_service_by_name<T: Service + 'static>(
        &self,
        service_name: impl Into<String>,
    ) -> Option<Arc<T>> {
        let name = service_name.into();
        let services = self.services.read().await;
        services.get(&name).and_then(|storage| {
            // Use type name matching first, then standard downcast
            // The type name check bypasses TypeId for verification, but downcast still uses TypeId
            // This works when TypeIds match (same import path) but may fail for different import paths
            // See documentation above for TypeId consistency requirements
            storage.try_extract::<T>()
        })
    }

    /// Get a registered service using its default service name
    ///
    /// ## Arguments
    /// * Type parameter `T` - Service type to retrieve
    ///
    /// ## Returns
    /// `Some(Arc<T>)` if service is registered, `None` otherwise
    ///
    /// ## Note
    /// Uses the service's `service_name()` method to determine the lookup name.
    /// For explicit control, use `get_service_by_name()` instead.
    ///
    /// ## TypeId Consistency Requirement
    /// **IMPORTANT**: See `get_service_by_name()` documentation for TypeId consistency requirements.
    /// Services must be registered and retrieved using the same import path.
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Prefer using helper methods for common services
    /// let actor_registry: Arc<ActorRegistry> = service_locator.actor_registry().await
    ///     .ok_or("ActorRegistry not registered")?;
    ///
    /// // For less common services, use get_service() or get_service_by_name()
    /// let registry: Arc<ReplyWaiterRegistry> = service_locator.get_service().await
    ///     .ok_or("ReplyWaiterRegistry not registered")?;
    /// ```
    pub async fn get_service<T: Service + 'static>(&self) -> Option<Arc<T>> {
        // Use type_name as the service name (default implementation)
        // NOTE: This may fail if the service was registered with a different import path
        // due to TypeId mismatch. Use get_service_by_name() with explicit service names for better control.
        let service_name = std::any::type_name::<T>().to_string();
        self.get_service_by_name::<T>(service_name).await
    }

    /// Get ActorRegistry service
    ///
    /// ## Returns
    /// `Some(Arc<ActorRegistry>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let registry = service_locator.actor_registry().await?;
    /// ```
    pub async fn actor_registry(&self) -> Option<Arc<ActorRegistry>> {
        self.get_service_by_name::<ActorRegistry>(ServiceName::ServiceNameActorRegistry.as_str())
            .await
    }

    /// Register ActorRegistry service
    ///
    /// ## Arguments
    /// * `registry` - The ActorRegistry to register
    pub async fn register_actor_registry(&self, registry: Arc<ActorRegistry>) {
        self.register_service_by_name(ServiceName::ServiceNameActorRegistry.as_str(), registry)
            .await;
    }

    /// Get VirtualActorManager service
    ///
    /// ## Returns
    /// `Some(Arc<VirtualActorManager>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let manager = service_locator.virtual_actor_manager().await?;
    /// ```
    pub async fn virtual_actor_manager(&self) -> Option<Arc<VirtualActorManager>> {
        self.get_service_by_name::<VirtualActorManager>(
            ServiceName::ServiceNameVirtualActorManager.as_str(),
        )
        .await
    }

    /// Get FacetManager service wrapper
    ///
    /// ## Returns
    /// `Some(Arc<FacetManagerServiceWrapper>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let facet_manager = service_locator.facet_manager().await?;
    /// ```
    pub async fn facet_manager(&self) -> Option<Arc<FacetManagerServiceWrapper>> {
        self.get_service_by_name::<FacetManagerServiceWrapper>(
            ServiceName::ServiceNameFacetManager.as_str(),
        )
        .await
    }

    /// Get FacetRegistry service wrapper
    ///
    /// ## Returns
    /// `Some(Arc<FacetRegistryServiceWrapper>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let facet_registry = service_locator.facet_registry().await?;
    /// ```
    pub async fn facet_registry(&self) -> Option<Arc<FacetRegistryServiceWrapper>> {
        self.get_service_by_name::<FacetRegistryServiceWrapper>(
            ServiceName::ServiceNameFacetRegistry.as_str(),
        )
        .await
    }
}
