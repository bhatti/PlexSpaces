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

//! Stable hashing for sharded storage keys.
//!
//! Sparse sharded indexes (the workflow recovery index, the journaling reminders indexes)
//! spread rows over a fixed number of index partitions by hashing a row key. The shard is
//! stored in the row, but every writer and reader derives it again from the key, so all nodes
//! and all releases must compute the same value.
//!
//! Decision: the hash is FNV-1a (64 bit) over the UTF-8 bytes, defined here once. It is
//! deliberately not `std::hash::DefaultHasher`/`RandomState`, whose output may differ between
//! Rust versions, processes and platforms. Changing the algorithm, the constants or the
//! reduction re-shards existing data: rows written earlier would be looked up in the wrong
//! partition. The golden values in the tests exist to make such a change fail loudly.

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// The stable shard of `key`, in `0..modulus`: FNV-1a of its bytes, reduced modulo `modulus`.
///
/// The result is identical on every platform, process and release.
///
/// # Panics
/// If `modulus` is zero.
///
/// # Examples
/// ```
/// use plexspaces_common::stable_bucket;
///
/// assert!(stable_bucket("execution-1", 8) < 8);
/// assert_eq!(stable_bucket("execution-1", 8), stable_bucket("execution-1", 8));
/// ```
pub fn stable_bucket(key: &str, modulus: u64) -> u64 {
    let hash = key.bytes().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    });
    hash % modulus
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_published_fnv1a_64_values() {
        // Fixed values: a change of the algorithm re-shards stored data
        assert_eq!(stable_bucket("", u64::MAX), 0xcbf2_9ce4_8422_2325);
        assert_eq!(stable_bucket("a", u64::MAX), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(stable_bucket("foobar", u64::MAX), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn shards_of_fixed_keys_never_change() {
        let shards: Vec<u64> = ["a", "foobar", "01EXEC0007", "actor@node-1"]
            .iter()
            .map(|key| stable_bucket(key, 8))
            .collect();
        assert_eq!(shards, [4, 0, 6, 4]);
    }

    #[test]
    fn results_are_bounded_by_the_modulus_and_deterministic() {
        for modulus in [1_u64, 2, 8, 64] {
            for n in 0..200 {
                let key = format!("key-{n}");
                let shard = stable_bucket(&key, modulus);
                assert!(shard < modulus);
                assert_eq!(shard, stable_bucket(&key, modulus));
            }
        }
    }

    #[test]
    fn keys_spread_over_every_shard() {
        let used: std::collections::HashSet<u64> = (0..200)
            .map(|n| stable_bucket(&format!("01EXEC{n:04}"), 8))
            .collect();
        assert_eq!(used.len(), 8);
    }

    #[test]
    #[should_panic]
    fn a_zero_modulus_panics() {
        stable_bucket("a", 0);
    }
}
