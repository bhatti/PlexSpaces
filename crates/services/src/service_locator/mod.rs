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

//! ServiceLocator - typed slots for the node's common services
//!
//! ## Purpose
//! ServiceLocator provides centralized registration and retrieval of the node's common
//! services. Outbound peer clients live in `plexspaces_actor::ClientsManager`, reached through
//! `get_clients_manager()`.
//!
//! ## Design Philosophy
//! - **Centralized Management**: Single place to register/get the node's common services
//! - **Clients Separate**: Peer channels and transport clients are owned by `ClientsManager`
//! - **Typed Slots**: Each service has its own typed slot; there is no name-keyed registry
//! - **Thread Safety**: Uses `Arc<RwLock<...>>` for read-heavy workloads
//!
//! ## Usage
//!
//! ### Registering Services
//! ```rust,ignore
//! let service_locator = Arc::new(ServiceLocatorImpl::new());
//!
//! let actor_registry = Arc::new(ActorRegistry::new(node_id, object_registry, metric_scope_admission));
//! service_locator.register_actor_registry(actor_registry.clone()).await;
//! // ActorRegistry owns PendingAsks internally — no separate registry needed.
//! ```
//!
//! ### Retrieving Services
//! ```rust,ignore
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
//! - `named_services`: typed registration and lookup of the actor registry, virtual actor
//!   manager, facet manager/registry and the concrete services the gRPC layer wraps.
//! - `slots`: services stored as trait objects (actor, channel, journal, metrics, ...).
//!
//! The read side is the `ServiceLocator` trait in `trait_impl`; the registration side is the
//! inherent methods in `registration` and the other accessor blocks; `fatal` terminates
//! the process on a fatal configuration error.

mod config;
mod fatal;
mod lifecycle;
mod locator;
mod named_services;
mod registration;
mod slots;
mod trait_impl;

#[cfg(test)]
mod tests;

pub(crate) use fatal::fatal_exit;
pub use locator::ServiceLocatorImpl;
pub use plexspaces_actor::ServiceName;
