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

//! ServiceLocator - Centralized service registration and gRPC client caching
//!
//! ## Purpose
//! ServiceLocator provides centralized service registration and retrieval, as well as
//! gRPC client caching for remote node communication. This eliminates the need to pass
//! individual services to every component and enables efficient connection reuse.
//!
//! ## Design Philosophy
//! - **Centralized Management**: Single place to register/get services
//! - **gRPC Client Pooling**: Reuse connections across ActorRefs (one client per node)
//! - **String-Based Registration**: Services registered/retrieved by string names (e.g., "ActorRegistry")
//! - **Type Safety**: Type-based service extraction with TypeId consistency requirements
//! - **Thread Safety**: Uses `Arc<RwLock<...>>` for read-heavy workloads
//!
//! ## TypeId Consistency Requirement
//! **IMPORTANT**: Services must be registered and retrieved using the **same import path** to ensure
//! TypeId consistency. Rust's `TypeId` can differ for the same type when accessed through different
//! import paths (e.g., `crate::T` vs `external_crate::T`), even though they resolve to the same type.
//!
//! The ServiceLocator uses string-based registration (bypassing TypeId for lookup) and type name
//! verification (bypassing TypeId for verification), but the final extraction still uses the standard
//! `downcast` method which requires TypeId matching.
//!
//! **Best Practice**: Use the external crate name (e.g., `plexspaces_actor::ActorFactoryImpl`) rather
//! than `crate::` when possible, to ensure consistent TypeIds across different compilation contexts.
//!
//! ## Usage
//!
//! ### Registering Services
//! ```rust,ignore
//! let service_locator = Arc::new(ServiceLocatorImpl::new());
//!
//! let actor_registry = Arc::new(ActorRegistry::new(node_id, object_registry, metric_scope_admission));
//! service_locator.register_service(actor_registry.clone());
//! // ActorRegistry owns PendingAsks internally — no separate registry needed.
//! ```
//!
//! ### Retrieving Services
//! ```rust,ignore
//! // Use helper methods for common services
//! let actor_registry: Arc<ActorRegistry> = service_locator.actor_registry().await
//!     .ok_or("ActorRegistry not registered")?;
//! let factory: Arc<dyn ActorFactory> = plexspaces_actor::get_actor_factory(&service_locator).await
//!     .ok_or("ActorFactoryImpl not registered")?;
//! ```
//!
//! ### Getting Node Info
//! ```rust,ignore
//! // Use ObjectRegistry to lookup node address, then create gRPC client
//! let object_registry = service_locator.get_object_registry().await?;
//! let registration = object_registry.lookup_full(&ctx, ObjectType::ObjectTypeNode, node_id).await?;
//! let node_address = registration.grpc_address;
//! ```
//!
//! ## Layout
//! `locator` holds the [`ServiceLocatorImpl`] state and its constructors. The inherent
//! accessors are split by concern, each an `impl ServiceLocatorImpl` block:
//! - `config`: node, security and runtime configuration, `is_auth_disabled`.
//! - `lifecycle`: the shutdown flag and the reminder dispatcher.
//! - `named_services`: the name-keyed registry (`register_service*`, `get_service*`) and the
//!   helpers over its well-known entries.
//! - `slots`: services stored as trait objects (actor, channel, journal, metrics, ...).
//! - `node_resolution`: peer node address resolution and the outbound gRPC transports.
//!
//! The trait views of it live in `trait_impl` (`ServiceLocator`, the read side) and
//! `initializable` (`InitializableServiceLocator`, the registration side); `channels` creates
//! mailboxes and channels, `storage` is the type-erased service registry entry and `fatal`
//! terminates the process on a fatal configuration error.

mod channels;
mod config;
mod fatal;
mod initializable;
mod lifecycle;
mod locator;
mod named_services;
mod node_resolution;
mod slots;
mod storage;
mod trait_impl;

#[cfg(test)]
mod tests;

pub use fatal::register_fatal_error_channel;
pub(crate) use fatal::fatal_exit;
pub use locator::ServiceLocatorImpl;
pub use plexspaces_actor::ServiceName;
pub use storage::ServiceStorage;
