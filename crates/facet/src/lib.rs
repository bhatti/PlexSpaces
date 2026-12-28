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

//! Facet system for dynamic behavior composition
//!
//! ## Purpose
//! Facets let actors gain cross-cutting capabilities (durability, timers, key-value access,
//! locks, ...) at runtime without inheritance or recompilation.
//!
//! ## Architecture Context
//! This crate sits below `plexspaces-actor` and `plexspaces-journaling`. It defines the
//! [`Facet`] trait, the per-actor [`FacetContainer`], the [`FacetRegistry`] of factories and a
//! few built-in facets ([`LoggingFacet`], [`MetricsFacet`]); capability
//! facets live in [`capabilities`]. Facets that need node services receive them as trait
//! objects built by the actor crate, which keeps this crate free of cyclic dependencies.

#![warn(missing_docs)]
#![warn(clippy::all)]

mod exit_reason;
mod facet;
mod facet_container;
mod facet_registry;
mod logging_facet;
mod metrics_facet;

pub use exit_reason::ExitReason;
pub use facet::{
    BeforeInterceptOutcome, ErrorHandling, Facet, FacetError, FacetMetadata, FacetRejection,
    InterceptResult,
};
pub use facet_container::FacetContainer;
pub use facet_registry::{FacetFactory, FacetRegistry};
pub use logging_facet::{LoggingFacet, LOGGING_FACET_DEFAULT_PRIORITY};
pub use metrics_facet::{MetricsFacet, METRICS_FACET_DEFAULT_PRIORITY};
pub use plexspaces_proto::facets::v1::FacetRejectionCode;

// Facet Manager - centralized facet management (keys actors by string ID)
pub mod facet_manager;
pub use facet_manager::FacetManager;

// Capabilities - facet implementations
pub mod capabilities;

// Event emitter
pub mod event_emitter;
pub use event_emitter::{EventEmitterFacet, EVENT_EMITTER_FACET_DEFAULT_PRIORITY};

// Role requirement of an actor
pub mod rbac_facet;
pub use rbac_facet::{RbacFacet, RbacFacetFactory, RBAC_FACET_TYPE};

// Virtual actor lifecycle facet trait
pub mod virtual_actor_lifecycle_facet;
pub use virtual_actor_lifecycle_facet::{VirtualActorLifecycleFacet, VirtualActorLifecycleState};

// Facet helpers for proto extraction
pub mod facet_helpers;
pub use facet_helpers::{
    create_facet_from_json, create_facets_from_config, extract_all_facet_configs,
    extract_facet_config, extract_facet_config_for_registration, has_facet_attached,
    has_facet_type, priority_from_config,
};
