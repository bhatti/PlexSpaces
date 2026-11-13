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

//! MPI-style data movement over the node's scoped TupleSpace
//!
//! Scatter, broadcast and gather exchange data through tuples. Synchronisation is not done
//! here: the framework shard-group barrier guarantees that every worker has processed its
//! compute message before the gather reads the results.

use anyhow::{anyhow, Result};
use plexspaces_tuplespace::{Pattern, PatternField, Tuple, TupleField, TupleSpaceProvider};
use std::time::Duration;

/// Rows owned by `worker_id` when `total_rows` are split across `num_workers`; the last worker
/// takes the remainder.
pub fn row_range(total_rows: usize, num_workers: usize, worker_id: usize) -> std::ops::Range<usize> {
    let rows_per_worker = total_rows / num_workers;
    let start = worker_id * rows_per_worker;
    let end = if worker_id == num_workers - 1 {
        total_rows
    } else {
        start + rows_per_worker
    };
    start..end
}

fn text(value: &str) -> TupleField {
    TupleField::String(value.to_string())
}

/// Pattern for the tuple `(kind, name, worker_id, <trailing_fields wildcards>)`; tuple arity
/// must match, so `trailing_fields` is the number of fields after the worker id.
fn worker_pattern(kind: &str, name: &str, worker_id: usize, trailing_fields: usize) -> Pattern {
    let mut fields = vec![
        PatternField::Exact(text(kind)),
        PatternField::Exact(text(name)),
        PatternField::Exact(TupleField::Integer(worker_id as i64)),
    ];
    fields.extend(std::iter::repeat_with(|| PatternField::Wildcard).take(trailing_fields));
    Pattern::new(fields)
}

fn json_field(tuple: &Tuple, index: usize) -> Result<&str> {
    match tuple.fields().get(index) {
        Some(TupleField::String(json)) => Ok(json),
        _ => Err(anyhow!("tuple field {index} is not a string")),
    }
}

/// MPI_Scatter: write each worker's rows as `("scatter", "matrix_rows", worker_id, rows_json)`.
pub async fn scatter_rows(
    space: &dyn TupleSpaceProvider,
    matrix: &[Vec<f64>],
    num_workers: usize,
) -> Result<()> {
    for worker_id in 0..num_workers {
        let range = row_range(matrix.len(), num_workers, worker_id);
        let rows_json = serde_json::to_string(&matrix[range])?;
        space
            .write(Tuple::new(vec![
                text("scatter"),
                text("matrix_rows"),
                TupleField::Integer(worker_id as i64),
                TupleField::String(rows_json),
            ]))
            .await?;
    }
    Ok(())
}

/// MPI_Bcast: write the vector once as `("broadcast", "vector", vector_json)`.
pub async fn broadcast_vector(space: &dyn TupleSpaceProvider, vector: &[f64]) -> Result<()> {
    space
        .write(Tuple::new(vec![
            text("broadcast"),
            text("vector"),
            TupleField::String(serde_json::to_string(vector)?),
        ]))
        .await?;
    Ok(())
}

/// Read the rows scattered to `worker_id`.
pub async fn read_assigned_rows(
    space: &dyn TupleSpaceProvider,
    worker_id: usize,
) -> Result<Vec<Vec<f64>>> {
    let tuples = space.read(&worker_pattern("scatter", "matrix_rows", worker_id, 1)).await?;
    let tuple = tuples
        .first()
        .ok_or_else(|| anyhow!("rows for worker {worker_id} not found"))?;
    Ok(serde_json::from_str(json_field(tuple, 3)?)?)
}

/// Read the broadcast vector.
pub async fn read_vector(space: &dyn TupleSpaceProvider) -> Result<Vec<f64>> {
    let pattern = Pattern::new(vec![
        PatternField::Exact(text("broadcast")),
        PatternField::Exact(text("vector")),
        PatternField::Wildcard,
    ]);
    let tuples = space.read(&pattern).await?;
    let tuple = tuples.first().ok_or_else(|| anyhow!("broadcast vector not found"))?;
    Ok(serde_json::from_str(json_field(tuple, 2)?)?)
}

/// Write a worker's partial result and how long it computed, as
/// `("gather", "partial_result", worker_id, result_json, compute_micros)`.
pub async fn write_partial_result(
    space: &dyn TupleSpaceProvider,
    worker_id: usize,
    partial: &[f64],
    compute_time: Duration,
) -> Result<()> {
    space
        .write(Tuple::new(vec![
            text("gather"),
            text("partial_result"),
            TupleField::Integer(worker_id as i64),
            TupleField::String(serde_json::to_string(partial)?),
            TupleField::Integer(compute_time.as_micros() as i64),
        ]))
        .await?;
    Ok(())
}

/// Result of [`gather_results`].
#[derive(Debug)]
pub struct Gathered {
    /// Partial results concatenated in worker order.
    pub values: Vec<f64>,
    /// Longest per-worker compute time, which is the critical path of the parallel phase.
    pub max_compute_time: Duration,
}

/// MPI_Gather: collect every worker's partial result in worker order.
pub async fn gather_results(space: &dyn TupleSpaceProvider, num_workers: usize) -> Result<Gathered> {
    let mut values = Vec::new();
    let mut max_compute_time = Duration::ZERO;
    for worker_id in 0..num_workers {
        let tuples = space.read(&worker_pattern("gather", "partial_result", worker_id, 2)).await?;
        let tuple = tuples
            .first()
            .ok_or_else(|| anyhow!("result of worker {worker_id} not found"))?;
        values.extend(serde_json::from_str::<Vec<f64>>(json_field(tuple, 3)?)?);
        match tuple.fields().get(4) {
            Some(TupleField::Integer(micros)) => {
                max_compute_time = max_compute_time.max(Duration::from_micros(*micros as u64));
            }
            _ => return Err(anyhow!("result of worker {worker_id} has no compute time")),
        }
    }
    Ok(Gathered { values, max_compute_time })
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_tuplespace::TupleSpaceFactory;

    #[test]
    fn row_range_covers_all_rows_with_remainder_on_last_worker() {
        assert_eq!(row_range(10, 3, 0), 0..3);
        assert_eq!(row_range(10, 3, 1), 3..6);
        assert_eq!(row_range(10, 3, 2), 6..10);
        assert_eq!(row_range(8, 2, 1), 4..8);
    }

    #[tokio::test]
    async fn scatter_broadcast_gather_roundtrip() {
        let space = TupleSpaceFactory::in_memory().space("tenant", "ns");
        let matrix = vec![vec![1.0, 2.0], vec![3.0, 4.0], vec![5.0, 6.0]];

        scatter_rows(space.as_ref(), &matrix, 2).await.unwrap();
        broadcast_vector(space.as_ref(), &[7.0, 8.0]).await.unwrap();

        assert_eq!(read_assigned_rows(space.as_ref(), 0).await.unwrap(), vec![vec![1.0, 2.0]]);
        assert_eq!(
            read_assigned_rows(space.as_ref(), 1).await.unwrap(),
            vec![vec![3.0, 4.0], vec![5.0, 6.0]]
        );
        assert_eq!(read_vector(space.as_ref()).await.unwrap(), vec![7.0, 8.0]);

        write_partial_result(space.as_ref(), 0, &[1.0], Duration::from_micros(30)).await.unwrap();
        write_partial_result(space.as_ref(), 1, &[2.0, 3.0], Duration::from_micros(50)).await.unwrap();
        let gathered = gather_results(space.as_ref(), 2).await.unwrap();
        assert_eq!(gathered.values, vec![1.0, 2.0, 3.0]);
        assert_eq!(gathered.max_compute_time, Duration::from_micros(50));
    }

    #[tokio::test]
    async fn gather_fails_when_a_worker_has_not_written() {
        let space = TupleSpaceFactory::in_memory().space("tenant", "ns");
        write_partial_result(space.as_ref(), 0, &[1.0], Duration::ZERO).await.unwrap();
        assert!(gather_results(space.as_ref(), 2).await.is_err());
    }

    #[tokio::test]
    async fn missing_inputs_are_errors() {
        let space = TupleSpaceFactory::in_memory().space("tenant", "ns");
        assert!(read_assigned_rows(space.as_ref(), 0).await.is_err());
        assert!(read_vector(space.as_ref()).await.is_err());
    }
}
