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

//! `ActorFactoryImpl`: builds, starts, activates and stops actors on this node.
//!
//! It depends on the `ServiceLocator` (registry, virtual actor manager, facet manager,
//! behavior registry), never on `Node`, to avoid a dependency cycle. Invariants: the tenant
//! and namespace are fixed from the caller's scope before any behavior is created, and an
//! actor is registered only after it reached `Active`.
//!
//! ## Module map
//! - `factory`: the type, service lookups and the `ActorFactory` trait implementation.
//! - `spawn`: spawning from an `ActorSpawnSpec` (identity, behavior, mailbox).
//! - `built_actor`: adopting and starting a built `ActorInstance`.
//! - `virtual_spawn`: the virtual actor branch of a spawn.
//! - `activation`: reactivating a passivated virtual actor.
//! - `stop`: explicit stop with tenant validation.
//! - `scope`: tenant/namespace scoping of spawn and stop.
//! - `object_registry`: object registry registration.
//! - `typed`: spawn helpers returning typed references.

mod activation;
mod built_actor;
mod factory;
mod idempotency;
mod object_registry;
mod scope;
mod spawn;
mod stop;
mod typed;
mod virtual_spawn;

#[cfg(test)]
mod tests;

pub(crate) use built_actor::spec_visibility;
pub(crate) use spawn::mailbox_config_for;
pub use factory::ActorFactoryImpl;
