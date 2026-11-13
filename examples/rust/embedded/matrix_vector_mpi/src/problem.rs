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

//! Test problem data and the sequential reference implementation

/// Build the `rows x cols` test matrix with `A[i][j] = i * cols + j + 1`.
pub fn create_test_matrix(rows: usize, cols: usize) -> Vec<Vec<f64>> {
    (0..rows)
        .map(|i| (0..cols).map(|j| (i * cols + j + 1) as f64).collect())
        .collect()
}

/// Build the test vector `x = [1, 2, ..., size]`.
pub fn create_test_vector(size: usize) -> Vec<f64> {
    (1..=size).map(|i| i as f64).collect()
}

/// Matrix-vector product of `rows` and `vector`, one dot product per row.
pub fn multiply_rows(rows: &[Vec<f64>], vector: &[f64]) -> Vec<f64> {
    rows.iter()
        .map(|row| row.iter().zip(vector).map(|(a, b)| a * b).sum())
        .collect()
}

/// Print a matrix, one row per line.
pub fn print_matrix(matrix: &[Vec<f64>]) {
    for row in matrix {
        print!("[");
        for (i, val) in row.iter().enumerate() {
            if i > 0 {
                print!("  ");
            }
            print!("{:3.0}", val);
        }
        println!("]");
    }
}

/// Print a vector on a single line.
pub fn print_vector(vector: &[f64]) {
    print!("[");
    for (i, val) in vector.iter().enumerate() {
        if i > 0 {
            print!(" ");
        }
        print!("{:3.0}", val);
    }
    println!("]");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_data_is_deterministic() {
        assert_eq!(create_test_matrix(2, 3), vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]]);
        assert_eq!(create_test_vector(3), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn multiply_rows_computes_dot_products() {
        let matrix = create_test_matrix(2, 3);
        let vector = create_test_vector(3);
        // [1 2 3].[1 2 3] = 14, [4 5 6].[1 2 3] = 32
        assert_eq!(multiply_rows(&matrix, &vector), vec![14.0, 32.0]);
    }
}
