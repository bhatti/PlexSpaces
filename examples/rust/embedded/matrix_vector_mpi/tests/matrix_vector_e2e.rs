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

//! End-to-end tests: the product computed on a framework shard group of workers (rows and vector
//! through the scoped TupleSpace, compute phase closed by the framework barrier) must equal the
//! sequential product.

use matrix_vector_mpi::*;
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::test_db::TestDb;

async fn run(num_rows: usize, num_cols: usize, num_workers: usize) -> (Vec<f64>, Vec<f64>, ComputeMetrics) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new(format!("mpi-test-{}-{}-{}", num_rows, num_cols, num_workers))
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    let config = MatrixVectorConfig { num_rows, num_cols, num_workers };
    let matrix = create_test_matrix(num_rows, num_cols);
    let vector = create_test_vector(num_cols);
    let (result, metrics) = multiply(node.service_locator(), &config, &matrix, &vector)
        .await
        .expect("multiply");
    (result, multiply_rows(&matrix, &vector), metrics)
}

#[tokio::test]
async fn matches_sequential_with_even_split() {
    let (result, expected, _) = run(8, 4, 2).await;
    assert_eq!(result, expected);
    assert_eq!(result.len(), 8);
}

#[tokio::test]
async fn matches_sequential_when_last_worker_takes_remainder() {
    let (result, expected, _) = run(10, 3, 3).await;
    assert_eq!(result, expected);
}

#[tokio::test]
async fn matches_sequential_with_single_worker() {
    let (result, expected, _) = run(5, 5, 1).await;
    assert_eq!(result, expected);
}

#[tokio::test]
async fn rejects_more_workers_than_rows() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("mpi-test-invalid")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;
    let config = MatrixVectorConfig { num_rows: 2, num_cols: 2, num_workers: 4 };
    let error = multiply(
        node.service_locator(),
        &config,
        &create_test_matrix(2, 2),
        &create_test_vector(2),
    )
    .await
    .expect_err("more workers than rows");
    assert!(error.to_string().contains("num_rows"));
}
