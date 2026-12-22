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

//! Re-export of the `ActorFactory` trait: the way components spawn, activate and stop actors
//! without depending on `Node`.
//!
//! The trait lives in `plexspaces-service-traits` so low-level crates can use it;
//! [`ActorFactoryImpl`](crate::ActorFactoryImpl) implements it here. Users normally spawn
//! through the SDK helpers (`spawn`, `spawn_with_facets`), which call the factory for them.
//!
//! Spawning an already built `ActorInstance` is not on the trait because it needs the concrete
//! type; call `ActorFactoryImpl::spawn_built_actor_impl`, available from
//! `ServiceLocator::actor_factory_impl()`.
//!
//! # Examples
//! ```rust,no_run
//! # use plexspaces_actor::{ActorFactory, RequestContext};
//! # use plexspaces_proto::actor::v1::ActorSpawnSpec;
//! # async fn demo(factory: &dyn ActorFactory, ctx: &RequestContext) -> Result<(), Box<dyn std::error::Error>> {
//! // A spec names the actor type, namespace and config; the factory builds and starts it.
//! let spec = ActorSpawnSpec::default();
//! let sender = factory.spawn_actor(ctx, &spec, vec![]).await?;
//! # let _ = sender;
//! # Ok(())
//! # }
//! ```

pub use plexspaces_service_traits::{ActorFactory, ActorFactoryError};
