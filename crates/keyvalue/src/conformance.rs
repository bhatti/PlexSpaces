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

//! Behavior every [`KeyValueStore`] backend must satisfy.
//!
//! Each backend's tests run [`all`] against a store, so SQLite, PostgreSQL, Redis, DynamoDB and
//! blob storage agree on semantics. Tenants and keys are unique per call, so a shared
//! persistent backend can be reused across runs.
//!
//! ## Contract
//! - Every operation is scoped to the context's `(tenant_id, namespace)`; nothing is visible
//!   across either boundary, whatever characters the names contain.
//! - `list_keys` matches a literal prefix (no wildcard characters, case-sensitive).
//! - TTLs have whole-second granularity, rounded up; a zero TTL is already expired. `put` clears
//!   any TTL.
//! - Keys up to 100 ASCII characters are supported everywhere; object storage rejects names
//!   whose encoded form exceeds a filesystem path segment.
//! - `increment` stores an 8-byte big-endian `i64`, creating the key at `delta` when missing, and
//!   is atomic.
//! - `cas` is atomic: `expected = None` means "must not exist". A successful swap of an
//!   existing key keeps its TTL.

use plexspaces_common::{KeyValueStore, KeyValueStoreError, RequestContext, RequestContextExt};
use std::sync::Arc;
use std::time::Duration;

/// The store under test.
pub type Store = Arc<dyn KeyValueStore>;

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", ulid::Ulid::new())
}

fn ctx(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

/// Put, get, overwrite, exists, and idempotent delete.
pub async fn basic_crud(store: Store) {
    let (ctx, key) = (ctx(&unique("t"), "ns"), unique("k"));

    assert_eq!(store.get(&ctx, &key).await.unwrap(), None);
    assert!(!store.exists(&ctx, &key).await.unwrap());

    store.put(&ctx, &key, b"one".to_vec()).await.unwrap();
    assert_eq!(store.get(&ctx, &key).await.unwrap(), Some(b"one".to_vec()));
    assert!(store.exists(&ctx, &key).await.unwrap());

    store.put(&ctx, &key, b"two".to_vec()).await.unwrap();
    assert_eq!(store.get(&ctx, &key).await.unwrap(), Some(b"two".to_vec()));

    store.delete(&ctx, &key).await.unwrap();
    store.delete(&ctx, &key).await.unwrap();
    assert_eq!(store.get(&ctx, &key).await.unwrap(), None);
}

/// The same key in different tenants or namespaces is independent, including names that would
/// collide under naive key concatenation.
pub async fn scopes_are_isolated(store: Store) {
    let key = unique("k");
    let scopes = [
        ("a", "b:c"),
        ("a:b", "c"),
        ("a#b", "c"),
        ("a", "b#c"),
        ("a*", "c"),
        ("a", "b/c"),
    ];
    for (i, (tenant, namespace)) in scopes.iter().enumerate() {
        let ctx = ctx(&format!("{tenant}-{}", unique("iso")), namespace);
        store.put(&ctx, &key, vec![i as u8]).await.unwrap();
        assert_eq!(store.get(&ctx, &key).await.unwrap(), Some(vec![i as u8]));
        assert_eq!(store.list_keys(&ctx, "").await.unwrap(), vec![key.clone()]);
    }

    let tenant = unique("t");
    let (one, two) = (ctx(&tenant, "one"), ctx(&tenant, "two"));
    store.put(&one, &key, b"1".to_vec()).await.unwrap();
    assert_eq!(
        store.get(&two, &key).await.unwrap(),
        None,
        "namespace boundary"
    );
    store.delete(&two, &key).await.unwrap();
    assert_eq!(store.get(&one, &key).await.unwrap(), Some(b"1".to_vec()));

    let other_tenant = ctx(&unique("t"), "one");
    assert_eq!(
        store.get(&other_tenant, &key).await.unwrap(),
        None,
        "tenant boundary"
    );
    assert!(store.list_keys(&other_tenant, "").await.unwrap().is_empty());
    assert!(!store.exists(&other_tenant, &key).await.unwrap());
}

/// Prefix listing is literal: `%`, `_`, `*` and case never widen the match.
pub async fn prefix_listing_is_literal(store: Store) {
    let ctx = ctx(&unique("t"), "ns");
    for key in ["a%b", "a_b", "aXb", "Ab", "a*b", "ab", "b"] {
        store.put(&ctx, key, b"v".to_vec()).await.unwrap();
    }
    let list = |prefix: &'static str| {
        let (store, ctx) = (store.clone(), ctx.clone());
        async move {
            let mut keys = store.list_keys(&ctx, prefix).await.unwrap();
            keys.sort();
            keys
        }
    };
    assert_eq!(list("a%").await, ["a%b"]);
    assert_eq!(list("a_").await, ["a_b"]);
    assert_eq!(list("a*").await, ["a*b"]);
    assert_eq!(list("A").await, ["Ab"]);
    assert_eq!(list("a").await, ["a%b", "a*b", "aXb", "a_b", "ab"]);
    assert_eq!(list("").await.len(), 7);
    assert_eq!(list("zzz").await, Vec::<String>::new());
    assert_eq!(store.list(&ctx, "A").await.unwrap(), ["Ab"]);
}

/// TTLs: remaining time is reported, `put` clears it, and a zero TTL is already expired.
pub async fn ttl_rules(store: Store) {
    let ctx = ctx(&unique("t"), "ns");
    let (kept, lapsed) = (unique("kept"), unique("lapsed"));

    store
        .put_with_ttl(&ctx, &kept, b"v".to_vec(), Duration::from_secs(60))
        .await
        .unwrap();
    let remaining = store.get_ttl(&ctx, &kept).await.unwrap().expect("ttl set");
    assert!(remaining > Duration::from_secs(50) && remaining <= Duration::from_secs(61));
    assert_eq!(store.get(&ctx, &kept).await.unwrap(), Some(b"v".to_vec()));

    store.put(&ctx, &kept, b"w".to_vec()).await.unwrap();
    assert_eq!(
        store.get_ttl(&ctx, &kept).await.unwrap(),
        None,
        "put clears the ttl"
    );

    store
        .put_with_ttl(&ctx, &lapsed, b"v".to_vec(), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(store.get(&ctx, &lapsed).await.unwrap(), None);
    assert!(!store.exists(&ctx, &lapsed).await.unwrap());
    assert!(!store.list_keys(&ctx, "").await.unwrap().contains(&lapsed));
    assert_eq!(store.get_ttl(&ctx, &lapsed).await.unwrap(), None);
    assert_eq!(store.get_ttl(&ctx, "missing").await.unwrap(), None);
}

/// Compare-and-swap: `None` expects absence; a wrong expectation changes nothing.
pub async fn cas_rules(store: Store) {
    let (ctx, key) = (ctx(&unique("t"), "ns"), unique("k"));

    assert!(!store
        .cas(&ctx, &key, Some(b"x".to_vec()), b"new".to_vec())
        .await
        .unwrap());
    assert_eq!(store.get(&ctx, &key).await.unwrap(), None);

    assert!(store
        .cas(&ctx, &key, None, b"first".to_vec())
        .await
        .unwrap());
    assert!(!store
        .cas(&ctx, &key, None, b"again".to_vec())
        .await
        .unwrap());
    assert!(!store
        .cas(&ctx, &key, Some(b"wrong".to_vec()), b"no".to_vec())
        .await
        .unwrap());
    assert_eq!(
        store.get(&ctx, &key).await.unwrap(),
        Some(b"first".to_vec())
    );

    assert!(store
        .cas(&ctx, &key, Some(b"first".to_vec()), b"second".to_vec())
        .await
        .unwrap());
    assert_eq!(
        store.get(&ctx, &key).await.unwrap(),
        Some(b"second".to_vec())
    );

    let leased = unique("leased");
    store
        .put_with_ttl(&ctx, &leased, b"a".to_vec(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(store
        .cas(&ctx, &leased, Some(b"a".to_vec()), b"b".to_vec())
        .await
        .unwrap());
    assert!(
        store.get_ttl(&ctx, &leased).await.unwrap().is_some(),
        "cas keeps the ttl"
    );
}

/// Increment creates, accumulates, goes negative, and rejects non-counter values.
pub async fn increment_rules(store: Store) {
    let (ctx, key) = (ctx(&unique("t"), "ns"), unique("k"));

    assert_eq!(store.increment(&ctx, &key, 5).await.unwrap(), 5);
    assert_eq!(store.increment(&ctx, &key, 3).await.unwrap(), 8);
    assert_eq!(store.increment(&ctx, &key, -10).await.unwrap(), -2);
    assert_eq!(
        store.get(&ctx, &key).await.unwrap(),
        Some((-2i64).to_be_bytes().to_vec()),
        "counters are 8-byte big-endian"
    );

    let text = unique("text");
    store
        .put(&ctx, &text, b"not a counter".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        store.increment(&ctx, &text, 1).await,
        Err(KeyValueStoreError::SerializationError(_))
    ));
    assert_eq!(
        store.get(&ctx, &text).await.unwrap(),
        Some(b"not a counter".to_vec())
    );

    // Leaving the i64 range is a precondition failure (not a storage fault) and changes nothing.
    let (high, low) = (unique("high"), unique("low"));
    assert_eq!(
        store.increment(&ctx, &high, i64::MAX).await.unwrap(),
        i64::MAX
    );
    assert_eq!(
        store.increment(&ctx, &low, i64::MIN).await.unwrap(),
        i64::MIN
    );
    for (key, delta, bound) in [(&high, 1, i64::MAX), (&low, -1, i64::MIN)] {
        assert!(matches!(
            store.increment(&ctx, key, delta).await,
            Err(KeyValueStoreError::SerializationError(_))
        ));
        assert_eq!(
            store.get(&ctx, key).await.unwrap(),
            Some(bound.to_be_bytes().to_vec())
        );
    }
}

/// Batch reads keep order and report missing keys; batch writes land.
pub async fn batch_operations(store: Store) {
    let ctx = ctx(&unique("t"), "ns");
    store
        .multi_put(&ctx, &[("a", b"1".to_vec()), ("b", b"2".to_vec())])
        .await
        .unwrap();
    assert_eq!(
        store.multi_get(&ctx, &["b", "missing", "a"]).await.unwrap(),
        vec![Some(b"2".to_vec()), None, Some(b"1".to_vec())]
    );
    assert_eq!(
        store.multi_get(&ctx, &[]).await.unwrap(),
        Vec::<Option<Vec<u8>>>::new()
    );
}

/// Concurrent increments add up and exactly one concurrent `cas(None, …)` wins.
pub async fn concurrent_updates_are_atomic(store: Store) {
    let (ctx, counter, slot) = (ctx(&unique("t"), "ns"), unique("counter"), unique("slot"));

    let increments: Vec<_> = (0..8)
        .map(|_| {
            let (store, ctx, counter) = (store.clone(), ctx.clone(), counter.clone());
            tokio::spawn(async move {
                for _ in 0..10 {
                    store.increment(&ctx, &counter, 1).await.unwrap();
                }
            })
        })
        .collect();
    for task in increments {
        task.await.unwrap();
    }
    assert_eq!(
        store.get(&ctx, &counter).await.unwrap(),
        Some(80i64.to_be_bytes().to_vec())
    );

    let claims: Vec<_> = (0..8u8)
        .map(|i| {
            let (store, ctx, slot) = (store.clone(), ctx.clone(), slot.clone());
            tokio::spawn(async move { store.cas(&ctx, &slot, None, vec![i]).await.unwrap() })
        })
        .collect();
    let mut winners = 0;
    for claim in claims {
        winners += usize::from(claim.await.unwrap());
    }
    assert_eq!(winners, 1);
}

/// Every kind of write and read stays inside its scope: cas, increment, TTL, batch reads and
/// delete in one tenant never see or change another's data, a hostile tenant name is just a
/// name, and an empty namespace (even for an admin) is a namespace of its own.
pub async fn operations_respect_scope(store: Store) {
    let key = unique("k");
    let (a, b) = (ctx(&unique("a"), "ns"), ctx(&unique("b"), "ns"));

    store.put(&a, &key, b"a-value".to_vec()).await.unwrap();
    assert!(
        store
            .cas(&b, &key, None, b"b-value".to_vec())
            .await
            .unwrap(),
        "b's key is absent"
    );
    assert!(!store
        .cas(&b, &key, Some(b"a-value".to_vec()), b"x".to_vec())
        .await
        .unwrap());
    assert_eq!(
        store.get(&a, &key).await.unwrap(),
        Some(b"a-value".to_vec())
    );
    assert_eq!(
        store.get(&b, &key).await.unwrap(),
        Some(b"b-value".to_vec())
    );

    let counter = unique("counter");
    store.increment(&a, &counter, 5).await.unwrap();
    assert_eq!(store.increment(&b, &counter, 1).await.unwrap(), 1);

    store
        .put_with_ttl(&a, "ttl", b"v".to_vec(), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(store.get_ttl(&b, "ttl").await.unwrap(), None);
    assert_eq!(
        store.multi_get(&b, &["ttl", &counter]).await.unwrap(),
        vec![None, Some(1i64.to_be_bytes().to_vec())]
    );

    store.delete(&b, &key).await.unwrap();
    assert_eq!(
        store.get(&a, &key).await.unwrap(),
        Some(b"a-value".to_vec())
    );

    let injection = ctx("x' OR '1'='1", "ns' OR '1'='1");
    assert!(store.list_keys(&injection, "").await.unwrap().is_empty());
    assert_eq!(store.get(&injection, &key).await.unwrap(), None);

    let tenant = unique("t");
    let admin = ctx(&tenant, "").with_admin(true);
    store
        .put(&ctx(&tenant, "ns"), &key, b"in-ns".to_vec())
        .await
        .unwrap();
    assert_eq!(store.get(&admin, &key).await.unwrap(), None);
    assert!(store.list_keys(&admin, "").await.unwrap().is_empty());
}

/// Unusual keys (empty, multi-byte, separators, long) are ordinary keys, and an expired key
/// can be claimed again by `cas(None)` and restarted by `increment`.
pub async fn key_shapes_and_expired_keys(store: Store) {
    let ctx = ctx(&unique("t"), "ns");
    let long = "x".repeat(100);
    let keys = [
        "",
        "ключ-ключ",
        "a b/c\\..\\d",
        "tab\tnew\nline",
        long.as_str(),
    ];
    for (i, key) in keys.iter().enumerate() {
        store.put(&ctx, key, vec![i as u8]).await.unwrap();
        assert_eq!(
            store.get(&ctx, key).await.unwrap(),
            Some(vec![i as u8]),
            "{key:?}"
        );
    }
    let mut listed = store.list_keys(&ctx, "").await.unwrap();
    listed.sort();
    let mut expected: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
    expected.sort();
    assert_eq!(listed, expected);
    assert_eq!(store.list_keys(&ctx, "ключ").await.unwrap(), ["ключ-ключ"]);

    let (claimed, counter) = (unique("claimed"), unique("counter"));
    for key in [&claimed, &counter] {
        store
            .put_with_ttl(&ctx, key, b"old".to_vec(), Duration::ZERO)
            .await
            .unwrap();
    }
    assert!(store
        .cas(&ctx, &claimed, None, b"new".to_vec())
        .await
        .unwrap());
    assert_eq!(
        store.get(&ctx, &claimed).await.unwrap(),
        Some(b"new".to_vec())
    );
    assert_eq!(store.increment(&ctx, &counter, 4).await.unwrap(), 4);
}

/// Every operation refuses a context without a tenant, with the typed error, and leaves nothing
/// behind.
pub async fn empty_tenant_is_refused(store: Store) {
    let (none, key) = (ctx("", "ns"), unique("k"));
    let refused = |what: &str, result: Result<(), KeyValueStoreError>| {
        assert!(
            matches!(result, Err(KeyValueStoreError::TenantRequired)),
            "{what}: {result:?}"
        );
    };

    refused("get", store.get(&none, &key).await.map(drop));
    refused("put", store.put(&none, &key, b"v".to_vec()).await);
    refused(
        "put_with_ttl",
        store
            .put_with_ttl(&none, &key, b"v".to_vec(), Duration::from_secs(60))
            .await,
    );
    refused("delete", store.delete(&none, &key).await);
    refused("exists", store.exists(&none, &key).await.map(drop));
    refused("list_keys", store.list_keys(&none, "").await.map(drop));
    refused(
        "cas",
        store.cas(&none, &key, None, b"v".to_vec()).await.map(drop),
    );
    refused("increment", store.increment(&none, &key, 1).await.map(drop));
    refused("get_ttl", store.get_ttl(&none, &key).await.map(drop));
    refused(
        "multi_get",
        store.multi_get(&none, &[key.as_str()]).await.map(drop),
    );
    refused(
        "multi_put",
        store
            .multi_put(&none, &[(key.as_str(), b"v".to_vec())])
            .await,
    );
}

/// Runs every scenario.
pub async fn all(store: Store) {
    empty_tenant_is_refused(store.clone()).await;
    basic_crud(store.clone()).await;
    scopes_are_isolated(store.clone()).await;
    operations_respect_scope(store.clone()).await;
    prefix_listing_is_literal(store.clone()).await;
    ttl_rules(store.clone()).await;
    cas_rules(store.clone()).await;
    increment_rules(store.clone()).await;
    batch_operations(store.clone()).await;
    key_shapes_and_expired_keys(store.clone()).await;
    concurrent_updates_are_atomic(store).await;
}
