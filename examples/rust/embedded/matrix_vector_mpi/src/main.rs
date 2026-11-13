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
//! This example demonstrates:
//! - A worker shard group created through the SDK shard-group client
//! - TupleSpace (from the node's scoped factory) for scatter, broadcast and gather
//! - The framework shard-group barrier closing the compute phase
//! - SDK annotations: `#[event_actor]`, `#[plexspaces_handlers(event)]`, `#[handler]`
//! - ConfigBootstrap for configuration

use anyhow::{anyhow, Result};
use matrix_vector_mpi::*;
use plexspaces_node::{ConfigBootstrap, NodeBuilder};
use tracing::info;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    info!("=== HPC Matrix-Vector Multiplication (MPI-style) ===");

    let config: MatrixVectorConfig = ConfigBootstrap::load_from_env_with_prefix("MATRIX_VECTOR_MPI")?;
    config.validate().map_err(|e| anyhow!(e))?;
    let MatrixVectorConfig { num_rows, num_cols, num_workers } = config;

    info!("Matrix A: {}x{} ({} elements)", num_rows, num_cols, num_rows * num_cols);
    info!("Vector x: {}x1", num_cols);
    info!("Workers:  {} (about {} rows/worker)", num_workers, num_rows / num_workers);

    let matrix = create_test_matrix(num_rows, num_cols);
    let vector = create_test_vector(num_cols);
    if num_rows <= 20 && num_cols <= 20 {
        info!("Matrix A:");
        print_matrix(&matrix);
        info!("Vector x:");
        print_vector(&vector);
    }

    let node = NodeBuilder::new("mpi-node").build_started().await;
    let (result, metrics) = multiply(node.service_locator(), &config, &matrix, &vector).await?;

    let expected = multiply_rows(&matrix, &vector);
    if result != expected {
        return Err(anyhow!("parallel result does not match the sequential computation"));
    }
    info!("Parallel result matches the sequential computation ({} values)", result.len());
    if num_rows <= 20 {
        info!("Result y = A x:");
        print_vector(&result);
    }

    metrics.print_detailed();
    Ok(())
}
