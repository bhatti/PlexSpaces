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

//! Supervision tree construction, traversal, and lifecycle management.
//!
//! ## Module map
//! - `child_trait`: [`SupervisedChild`], the interface shared by actors and supervisors.
//! - `construction`: building a supervisor.
//! - `relations`: registry hierarchy, links and events between a supervisor and its children.
//! - `children`: adding and removing worker children.
//! - `supervisor_children`: adding and removing child supervisors.
//! - `dynamic`: starting, deleting and restarting children of a running supervisor.
//! - `lifecycle`: start and stop of a supervisor as a child (bottom-up start with rollback).
//! - `shutdown`: cascading shutdown.
//! - `rebuild`: starting a subtree again from its declared specs.
//! - `queries`: statistics and child listings.

mod child_trait;
mod children;
mod construction;
mod dynamic;
mod lifecycle;
mod queries;
mod rebuild;
mod relations;
pub(in crate::supervisor) mod shutdown;
mod supervisor_children;

#[cfg(test)]
mod tests;

pub use child_trait::SupervisedChild;
