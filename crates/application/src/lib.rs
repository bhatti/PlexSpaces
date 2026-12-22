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

//! Application lifecycle for PlexSpaces (Erlang/OTP-style): the `Application` trait, the per-node
//! `ApplicationManagerImpl` (registration, dependency-ordered start and stop), and the two
//! implementations, `SpecApplication` (native supervision tree) and `WasmApplication` (WASM
//! module). Data models come from `plexspaces_proto`. The manager is not in the `ServiceLocator`;
//! reach it through the node.

pub mod application_trait;
pub use application_trait::{
    Application, ApplicationError, ApplicationNode, ApplicationSettings, FailureCause,
};

pub mod application_manager;
pub use application_manager::ApplicationManagerImpl;

/// Short name for `ApplicationManagerImpl`, which implements `plexspaces_actor::ApplicationManager`.
pub type ApplicationManager = ApplicationManagerImpl;

pub mod child_spec_util;
pub mod lifecycle_report;
pub(crate) mod root_slot;
pub(crate) mod tree_assembly;

#[cfg(test)]
mod test_recorder;
#[cfg(test)]
mod test_stop_factory;

pub mod application_impl;
pub mod application_manager_ext;
#[cfg(feature = "wasm")]
pub mod wasm_application;
#[cfg(feature = "wasm")]
pub mod wasm_message_sender;

pub use application_impl::SpecApplication;
pub use application_manager_ext::ApplicationManagerExt;
#[cfg(feature = "wasm")]
pub use wasm_application::{GuestDurability, WasmApplication};

pub use plexspaces_proto::application::v1::{
    ApplicationRuntimeState, ApplicationSpec, ApplicationStatus, ApplicationType,
};
pub use plexspaces_proto::v1::application::{
    ApplicationState, ApplicationStatistics, HealthStatus,
};
