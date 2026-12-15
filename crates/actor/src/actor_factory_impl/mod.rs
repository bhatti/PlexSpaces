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

//! ActorFactory implementation
//!
//! ## Purpose
//! Provides an ActorFactory implementation that spawns actors using ActorRegistry
//! and other services from ServiceLocator. This decouples ActorFactory from Node directly.
//!
//! ## Design
//! ActorFactoryImpl depends only on ServiceLocator, not Node directly.
//! It uses ActorRegistry, VirtualActorManager, and other services to spawn actors.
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

pub use factory::ActorFactoryImpl;
