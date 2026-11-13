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

//! HPC Matrix-Vector Multiplication with MPI-style Collective Operations
//!
//! Row-wise parallel matrix-vector product on a framework shard group. Data moves through the
//! scoped TupleSpace (scatter, broadcast, gather) and the compute phase is closed by the
//! framework shard-group barrier.

pub mod config;
pub mod metrics;
pub mod mpi_ops;
pub mod problem;
pub mod runner;
pub mod worker_actor;

pub use config::MatrixVectorConfig;
pub use metrics::ComputeMetrics;
pub use problem::{create_test_matrix, create_test_vector, multiply_rows, print_matrix, print_vector};
pub use runner::multiply;
pub use worker_actor::WorkerActor;
