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

//! Workflow Service gRPC implementation
//!
//! ## Purpose
//! Implements the gRPC WorkflowService for workflow orchestration.
//! Delegates to the `WorkflowStorage` trait object for metadata operations and WorkflowExecutor
//! for execution operations.
//!
//! ## Layout
//! - `service`: [`WorkflowServiceImpl`], request-context extraction and error mapping.
//! - `grpc`: the `WorkflowService` routing table.
//! - `definitions`, `executions`: the handlers for the two resource families.

mod definitions;
mod executions;
mod grpc;
mod service;

#[cfg(test)]
mod tests;

pub use service::WorkflowServiceImpl;
