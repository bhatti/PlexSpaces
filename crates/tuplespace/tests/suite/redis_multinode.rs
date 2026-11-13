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

//! Two independent nodes sharing one Redis scope.
//!
//! Each "node" is its own `RedisStorage` connection with the same key prefix, tenant and
//! namespace, as separate processes would have.
//!
//! Run with a Redis server:
//! `PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379 cargo test -p plexspaces-tuplespace --features redis-backend --test main redis_multinode -- --ignored`

#![cfg(feature = "redis-backend")]

use plexspaces_tuplespace::storage::redis::{RedisConfig, RedisStorage};
use plexspaces_tuplespace::storage::TupleSpaceStorage;
use plexspaces_tuplespace::{Pattern, PatternField, Tuple, TupleField};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Two nodes (connections) sharing `prefix`, each viewing the same tenant and namespace.
async fn two_nodes(prefix: &str) -> (Arc<dyn TupleSpaceStorage>, Arc<dyn TupleSpaceStorage>) {
    let url = std::env::var("PLEXSPACES_TEST_REDIS_URL")
        .expect("PLEXSPACES_TEST_REDIS_URL must be set");
    let node = || async {
        RedisStorage::new(RedisConfig {
            connection_string: url.clone(),
            key_prefix: prefix.to_string(),
            enable_pubsub: false,
        })
        .await
        .unwrap()
        .scoped("tenant", "namespace")
    };
    (node().await, node().await)
}

fn wildcard() -> Pattern {
    Pattern::new(vec![PatternField::Wildcard])
}

#[tokio::test]
#[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
async fn tuple_written_on_one_node_is_visible_on_another() {
    let (node1, node2) = two_nodes(&format!("multinode-{}", ulid::Ulid::new())).await;

    node1
        .write(Tuple::new(vec![TupleField::String("sensor".into())]))
        .await
        .unwrap();

    assert_eq!(node2.count(wildcard()).await.unwrap(), 1);
    assert_eq!(node2.read(wildcard(), None).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires Redis: set PLEXSPACES_TEST_REDIS_URL"]
async fn nodes_never_take_the_same_tuple() {
    let (node1, node2) = two_nodes(&format!("multinode-{}", ulid::Ulid::new())).await;
    node1
        .write_batch(
            (0..40)
                .map(|i| Tuple::new(vec![TupleField::Integer(i)]))
                .collect(),
        )
        .await
        .unwrap();

    let drain = |node: Arc<dyn TupleSpaceStorage>| {
        tokio::spawn(async move {
            let mut taken = Vec::new();
            loop {
                let batch = node.take(wildcard(), 3, None).await.unwrap();
                if batch.is_empty() {
                    return taken;
                }
                taken.extend(batch);
            }
        })
    };
    let (a, b) = (drain(node1), drain(node2));
    let mut all = a.await.unwrap();
    all.extend(b.await.unwrap());

    assert_eq!(all.len(), 40);
    let distinct: BTreeSet<_> = all
        .iter()
        .map(|t| format!("{:?}", t.fields()))
        .collect();
    assert_eq!(distinct.len(), 40, "no tuple taken twice");
}
