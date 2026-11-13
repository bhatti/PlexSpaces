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

//! Virtual Actor Manager for Orleans-inspired virtual actor lifecycle
//!
//! ## Purpose
//! Manages virtual actors (actors that are always addressable but activated on-demand).
//! Virtual actors are registered by type and can be messaged without explicit creation.
//!
//! ## Architecture Context
//! VirtualActorManager is the source of truth for virtual actor metadata. It tracks:
//! - Virtual actor types (for type-based registration - WASM and Rust applications)
//! - Individual virtual actor instances (for activation tracking)
//! - Pending activations (messages queued during activation)
//!
//! ActorRegistry tracks active instances and MessageSenders, but VirtualActorManager
//! tracks the virtual actor lifecycle metadata.
//!
//! ## Tenant isolation
//! Every map is keyed by tenant (instances and pending messages by tenant and actor id, types
//! and definitions by tenant, namespace and type), and every operation takes the caller's
//! `RequestContext`. A tenant therefore only ever finds its own registrations, so it can
//! neither message nor activate another tenant's virtual actor, and the same type name in two
//! tenants yields two independent specs.
//!
//! ## Proto-First Design
//! - `ActorSpawnSpec` is the canonical data shape for all metadata
//! - Uses actor_id factory methods for consistent ID parsing/construction
//! - All metadata follows proto definitions
//!
//! ## Module map
//! - `types`: metadata, tenant-scoped keys, active-instance tracking, errors.
//! - `registry`: the tenant-keyed metadata store.
//! - `manager`: [`VirtualActorManager`].
//! - `activation_guard`: the single-flight activation guard and its wait handle.
//! - `registration`: registering instances, types and definitions; metadata queries.
//! - `activation`: facets, queued messages, active tracking.
//! - `passivation`: LRU eviction and last-access tracking.
//! - `successor`: hand-over of mail refused by a draining incarnation to the next one.
//! - `namespace`: removal of everything a tenant owns in a namespace.
//! - `wasm_payload`: the WASM init payload computed on every activation.

mod activation;
mod activation_guard;
mod manager;
mod namespace;
mod passivation;
mod registration;
mod registry;
mod successor;
mod types;
mod wasm_payload;

#[cfg(test)]
mod tests;

pub use activation::{QueuedMessage, MAX_PENDING_MESSAGES_PER_INSTANCE};
pub use activation_guard::{
    ActivationAttempt, ActivationGuard, ActivationWait, ActivationWaitTimedOut,
    ACTIVATION_WAIT_TIMEOUT,
};
pub use manager::VirtualActorManager;
pub use passivation::AccessHandle;
pub use types::{
    ActiveInstance, VirtualActorError, VirtualActorMetadata, VirtualActorNamespaceCleanup,
};
pub use wasm_payload::wasm_init_payload;
