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

//! # PlexSpaces Resource-Aware Scheduling Service
//!
//! ## Purpose
//! Implements two-layer resource-aware scheduling:
//! - **Layer 1 (Actor-Level)**: Place actors on nodes that match resource requirements and labels
//! - **Layer 2 (Task-Level)**: Route tasks to appropriate actors based on groups and load
//!
//! ## Architecture Context
//! This crate provides the scheduling service that runs on every node:
//! - **gRPC Service**: SchedulingService for actor placement requests
//! - **Background Scheduler**: Processes requests asynchronously; schedulers on several nodes
//!   coordinate through a claim on each request in the state store, not a lock or lease
//! - **State Store**: Tracks scheduling requests and status, and arbitrates the claims
//! - **Node Selector**: Selects best node based on resources and labels
//! - **Capacity Tracker**: Tracks node capacity via ObjectRegistry

pub mod background;
pub mod capacity_tracker;
pub mod node_selector;
pub mod service;
pub mod state_store;
pub mod task_router;

pub use service::{internal_failure, SchedulingServiceImpl};
pub use task_router::{RoutingStrategy, TaskDelivery, TaskRouter, TaskRouterError, TaskRouterResult};

#[cfg(any(feature = "sqlite-backend", feature = "postgres-backend"))]
pub use state_store::sql::SqliteSchedulingStateStore;

#[cfg(feature = "ddb-backend")]
pub use state_store::ddb::DynamoDBSchedulingStateStore;

pub use state_store::{
    create_state_store_from_shared_db, SchedulingStateStore, SchedulingStoreError,
};
