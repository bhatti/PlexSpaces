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

//! Actor registry: the single source of truth for local actors, their indexes,
//! links/monitors, hierarchy, and message delivery.
//!
//! Split by concern; `ActorRegistry` is defined in `registry` and extended by
//! one `impl` block per concern module.

mod dispatch;
mod error;
mod hierarchy;
mod lifecycle_events;
mod links_monitors;
mod lookup;
mod messaging;
mod metrics;
mod quota;
mod registration;
mod registry;
mod resolve;
mod termination;
mod termination_watch;

#[cfg(test)]
mod namespace_grant_tests;
#[cfg(test)]
mod successor_tests;
#[cfg(test)]
mod tenancy_tests;
#[cfg(test)]
mod termination_watch_tests;
#[cfg(test)]
mod tests;

pub use crate::actor_monitor::MonitorLink;
pub use error::ActorRegistryError;
pub use quota::{ActorQuotaLimits, DEFAULT_MAX_ACTORS_PER_TENANT};
pub(crate) use lifecycle_events::lifecycle_event;
pub use lifecycle_events::{
    LifecycleSubscription, LifecycleSubscriptionId, TooManyLifecycleSubscribers,
    LIFECYCLE_SUBSCRIBER_CAPACITY, MAX_LIFECYCLE_SUBSCRIBERS,
};
pub(crate) use metrics::{MessageTypeLabels, ScopeMetrics, OTHER_MESSAGE_TYPE_LABEL};
#[cfg(test)]
pub(crate) use metrics::MAX_MESSAGE_TYPE_LABELS;
pub(crate) use registry::ScopedActorKey;
pub(crate) use termination_watch::{ActorExit, WatchedActor};
pub use registry::{ActorRegistrationParams, ActorRegistry};
