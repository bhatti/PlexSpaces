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

//! Behavior every [`TupleSpaceStorage`] backend must satisfy.
//!
//! Each backend's tests call these with a root storage, so isolation and take semantics are
//! checked identically for SQLite, PostgreSQL, Redis and DynamoDB. Tenant names are unique per
//! run, so a shared persistent backend can be reused across runs.

use super::TupleSpaceStorage;
use crate::{Pattern, PatternField, Tuple, TupleField};
use std::collections::BTreeSet;
use std::sync::Arc;

fn tuple_of(value: i64) -> Tuple {
    Tuple::new(vec![TupleField::Integer(value)])
}

fn any_tuple() -> Pattern {
    Pattern::new(vec![PatternField::Wildcard])
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", ulid::Ulid::new())
}

fn value_of(tuple: &Tuple) -> i64 {
    match &tuple.fields()[0] {
        TupleField::Integer(v) => *v,
        other => panic!("unexpected field {other:?}"),
    }
}

/// Tuples written in one tenant or namespace are invisible to every other scope.
pub async fn scopes_are_isolated(root: Arc<dyn TupleSpaceStorage>) {
    let tenant_a = unique("tenant-a");
    let a = root.scoped(&tenant_a, "ns");
    let b = root.scoped(&unique("tenant-b"), "ns");
    let a_other_ns = root.scoped(&tenant_a, "other");

    a.write(tuple_of(1)).await.unwrap();

    assert_eq!(a.count(any_tuple()).await.unwrap(), 1);
    assert_eq!(b.count(any_tuple()).await.unwrap(), 0);
    assert_eq!(a_other_ns.count(any_tuple()).await.unwrap(), 0);
    assert!(!b.exists(any_tuple()).await.unwrap());
    assert!(b.read(any_tuple(), None).await.unwrap().is_empty());
    assert!(b
        .take(any_tuple(), usize::MAX, None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(a.stats().await.unwrap().tuple_count, 1);
    assert_eq!(b.stats().await.unwrap().tuple_count, 0);
    assert_eq!(
        a.count(any_tuple()).await.unwrap(),
        1,
        "b's take must not remove a's tuple"
    );
}

/// `clear` removes only the calling scope's tuples.
pub async fn clear_is_scoped(root: Arc<dyn TupleSpaceStorage>) {
    let a = root.scoped(&unique("tenant-a"), "ns");
    let b = root.scoped(&unique("tenant-b"), "ns");
    a.write(tuple_of(1)).await.unwrap();
    b.write(tuple_of(2)).await.unwrap();

    a.clear().await.unwrap();

    assert_eq!(a.count(any_tuple()).await.unwrap(), 0);
    assert_eq!(b.count(any_tuple()).await.unwrap(), 1);
}

/// `take` removes at most `limit` tuples and leaves the rest.
pub async fn take_honors_limit(root: Arc<dyn TupleSpaceStorage>) {
    let space = root.scoped(&unique("tenant"), "ns");
    space
        .write_batch((1..=3).map(tuple_of).collect())
        .await
        .unwrap();

    let taken = space.take(any_tuple(), 2, None).await.unwrap();

    assert_eq!(taken.len(), 2);
    assert_eq!(space.count(any_tuple()).await.unwrap(), 1);
    assert!(space.take(any_tuple(), 0, None).await.unwrap().is_empty());
    assert_eq!(space.count(any_tuple()).await.unwrap(), 1);
}

/// Concurrent takers never receive the same tuple, and none is lost.
pub async fn concurrent_takers_claim_distinct_tuples(root: Arc<dyn TupleSpaceStorage>) {
    let space = root.scoped(&unique("tenant"), "ns");
    space
        .write_batch((0..20).map(tuple_of).collect())
        .await
        .unwrap();

    let takers: Vec<_> = (0..4)
        .map(|_| {
            let space = Arc::clone(&space);
            tokio::spawn(async move {
                let mut mine = Vec::new();
                loop {
                    let batch = space.take(any_tuple(), 2, None).await.unwrap();
                    if batch.is_empty() {
                        return mine;
                    }
                    mine.extend(batch.iter().map(value_of));
                }
            })
        })
        .collect();

    let mut all = Vec::new();
    for taker in takers {
        all.extend(taker.await.unwrap());
    }
    assert_eq!(all.len(), 20, "every tuple taken exactly once");
    assert_eq!(
        all.iter().collect::<BTreeSet<_>>().len(),
        20,
        "no tuple taken twice"
    );
}

/// Writes, pattern reads, counts, existence checks and statistics agree.
pub async fn basic_operations(root: Arc<dyn TupleSpaceStorage>) {
    let space = root.scoped(&unique("tenant"), "ns");
    let job = |n: i64| {
        Tuple::new(vec![
            TupleField::String("job".into()),
            TupleField::Integer(n),
        ])
    };
    space.write(job(1)).await.unwrap();
    space.write_batch(vec![job(2), job(3)]).await.unwrap();
    space
        .write(Tuple::new(vec![
            TupleField::String("log".into()),
            TupleField::Integer(9),
        ]))
        .await
        .unwrap();

    let jobs = Pattern::new(vec![
        PatternField::Exact(TupleField::String("job".into())),
        PatternField::Wildcard,
    ]);
    let exact = Pattern::new(vec![
        PatternField::Exact(TupleField::String("job".into())),
        PatternField::Exact(TupleField::Integer(2)),
    ]);
    let wrong_arity = any_tuple();

    assert_eq!(space.read(jobs.clone(), None).await.unwrap().len(), 3);
    assert_eq!(space.count(jobs.clone()).await.unwrap(), 3);
    assert!(space.exists(exact.clone()).await.unwrap());
    assert_eq!(
        space.count(wrong_arity).await.unwrap(),
        0,
        "arity must match"
    );
    assert_eq!(space.read(exact, None).await.unwrap().len(), 1);
    assert_eq!(space.stats().await.unwrap().tuple_count, 4);
}

/// A blocking take returns as soon as a matching tuple is written.
pub async fn blocking_take_waits_for_a_tuple(root: Arc<dyn TupleSpaceStorage>) {
    let space = root.scoped(&unique("tenant"), "ns");
    let taker = {
        let space = Arc::clone(&space);
        tokio::spawn(async move {
            space
                .take(any_tuple(), 1, Some(std::time::Duration::from_secs(10)))
                .await
        })
    };
    tokio::task::yield_now().await;
    space.write(tuple_of(42)).await.unwrap();

    let taken = taker.await.unwrap().unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(space.count(any_tuple()).await.unwrap(), 0);
}
