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

//! Bookkeeping for virtual actors: actors that always have an address and are started on demand.
//!
//! Terms:
//! - **Virtual actor**: you can message it by id without creating it first.
//! - **Activation**: starting the real instance when the first message arrives.
//! - **Passivation**: stopping an idle instance to free memory. Its id stays valid and the next
//!   message activates it again.
//!
//! `VirtualActorManager` stores only metadata (specs, lifecycle facet, queued messages, LRU
//! stamps). `ActorRegistry` still tracks the running instances. Callers are the actor factory,
//! the message loop and the node's idle monitor.
//!
//! Invariants:
//! - Every map is keyed by tenant and every call takes the caller's `RequestContext`, so one
//!   tenant never sees or activates another tenant's virtual actors.
//! - At most one activation of an instance runs at a time (see `activation_guard`).
//!
//! Modules:
//! - `types`: metadata, tenant-scoped keys, active-instance tracking, errors.
//! - `registry`: the tenant-keyed metadata store.
//! - `manager`: [`VirtualActorManager`].
//! - `activation_guard`: single-flight activation guard and its wait handle.
//! - `registration`: registering instances, types and definitions; metadata queries.
//! - `activation`: facets, queued messages, active tracking.
//! - `passivation`: LRU eviction and last-access tracking.
//! - `successor`: hands mail refused by a draining incarnation to the next one.
//! - `namespace`: removes everything a tenant owns in a namespace.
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
