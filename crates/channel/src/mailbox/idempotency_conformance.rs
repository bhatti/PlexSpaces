// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Behavior every [`IdempotencyStore`] backend must satisfy.
//!
//! Each backend's tests run [`all`] against a freshly built store, so the in-memory and SQLite
//! stores agree on semantics (the same pattern as `plexspaces-keyvalue`'s conformance suite).
//! Time-dependent behavior (TTL expiry) is not part of the shared contract because each backend
//! reads a different clock; the backends test expiry themselves.
//!
//! ## Contract
//! - The first `claim` of a key returns `NewClaim`; until `complete_record` it returns
//!   `InFlight`; afterwards `Completed` carrying the stored response.
//! - Under concurrent claims of one key, exactly one caller sees `NewClaim`.
//! - `abort_record` releases an in-flight key (the next claim is new) but never un-completes a
//!   completed key; aborting or completing an unknown key is a harmless no-op.
//! - `peek` reports `None` / in flight / completed (with the stored response) and never creates
//!   or changes an entry: a key that was only peeked is still `NewClaim` afterwards.
//! - Entries are scoped to `(tenant_id, namespace)`, whatever characters the names contain.
//! - `cleanup_expired` never removes live entries.

use bytes::Bytes;
use plexspaces_service_traits::{IdempotencyClaim, IdempotencyStatus, IdempotencyStore};
use std::sync::Arc;

/// The store under test.
pub type Store = Arc<dyn IdempotencyStore>;

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", ulid::Ulid::new())
}

/// Run every conformance case against `store`.
pub async fn all(store: Store) {
    new_then_in_flight_then_completed(store.clone()).await;
    completed_returns_the_stored_response(store.clone()).await;
    abort_releases_an_in_flight_key(store.clone()).await;
    abort_never_uncompletes(store.clone()).await;
    abort_and_complete_of_unknown_keys_are_noops(store.clone()).await;
    peek_reads_without_creating_a_record(store.clone()).await;
    scopes_are_isolated(store.clone()).await;
    exactly_one_concurrent_winner(store.clone()).await;
    cleanup_keeps_live_entries(store).await;
}

/// The key lifecycle: `NewClaim`, `InFlight`, then `Completed`.
pub async fn new_then_in_flight_then_completed(store: Store) {
    let (t, ns, key) = (unique("t"), "ns", unique("k"));
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::NewClaim
    ));
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::InFlight
    ));
    store.complete_record(&t, ns, &key, None).await.unwrap();
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::Completed(None)
    ));
}

/// A completed key replays the exact response bytes.
pub async fn completed_returns_the_stored_response(store: Store) {
    let (t, ns, key) = (unique("t"), "ns", unique("k"));
    store.claim(&t, ns, &key).await.unwrap();
    let payload = Bytes::from_static(b"\x00response\xff");
    store
        .complete_record(&t, ns, &key, Some(payload.clone()))
        .await
        .unwrap();
    match store.claim(&t, ns, &key).await.unwrap() {
        IdempotencyClaim::Completed(Some(stored)) => assert_eq!(stored, payload),
        other => panic!("expected Completed(Some), got {other:?}"),
    }
}

/// Aborting an in-flight key lets the next claimant own it.
pub async fn abort_releases_an_in_flight_key(store: Store) {
    let (t, ns, key) = (unique("t"), "ns", unique("k"));
    store.claim(&t, ns, &key).await.unwrap();
    store.abort_record(&t, ns, &key).await.unwrap();
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::NewClaim
    ));
}

/// A completed key stays completed when someone aborts it.
pub async fn abort_never_uncompletes(store: Store) {
    let (t, ns, key) = (unique("t"), "ns", unique("k"));
    store.claim(&t, ns, &key).await.unwrap();
    store.complete_record(&t, ns, &key, None).await.unwrap();
    store.abort_record(&t, ns, &key).await.unwrap();
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::Completed(None)
    ));
}

/// Aborting or completing a key nobody claimed neither errors nor creates an entry.
pub async fn abort_and_complete_of_unknown_keys_are_noops(store: Store) {
    let (t, aborted, completed) = (unique("t"), unique("k"), unique("k"));
    store.abort_record(&t, "ns", &aborted).await.unwrap();
    store
        .complete_record(&t, "ns", &completed, Some(Bytes::from_static(b"x")))
        .await
        .unwrap();
    for key in [aborted, completed] {
        assert!(matches!(
            store.claim(&t, "ns", &key).await.unwrap(),
            IdempotencyClaim::NewClaim
        ));
    }
}

/// `peek` follows the key lifecycle but never claims: an unknown key stays unclaimed.
pub async fn peek_reads_without_creating_a_record(store: Store) {
    let (t, ns, key) = (unique("t"), "ns", unique("k"));
    assert!(
        store.peek(&t, ns, &key).await.unwrap().is_none(),
        "unknown key"
    );
    assert!(
        store.peek(&t, ns, &key).await.unwrap().is_none(),
        "peeking must not leave an in-flight record behind"
    );
    assert!(matches!(
        store.claim(&t, ns, &key).await.unwrap(),
        IdempotencyClaim::NewClaim
    ));
    assert!(matches!(
        store.peek(&t, ns, &key).await.unwrap(),
        Some(IdempotencyStatus::InFlight)
    ));
    let payload = Bytes::from_static(b"reply");
    store
        .complete_record(&t, ns, &key, Some(payload.clone()))
        .await
        .unwrap();
    match store.peek(&t, ns, &key).await.unwrap() {
        Some(IdempotencyStatus::Completed(Some(stored))) => assert_eq!(stored, payload),
        other => panic!("expected Completed(Some), got {other:?}"),
    }
    let other_scope = unique("t");
    assert!(
        store.peek(&other_scope, ns, &key).await.unwrap().is_none(),
        "peek is scoped like claim"
    );
}

/// The same key in different tenants or namespaces is independent, including names that would
/// collide under naive string concatenation.
pub async fn scopes_are_isolated(store: Store) {
    let key = unique("k");
    let scopes = [
        ("a", "b\u{0}c"),
        ("a\u{0}b", "c"),
        ("a:b", "c"),
        ("a", "b:c"),
        ("a/b", "c"),
        ("a", "b/c"),
        ("A", "bc"),
        ("a", "BC"),
    ];
    let prefix = unique("scope");
    for (tenant, namespace) in scopes {
        let tenant = format!("{prefix}{tenant}");
        assert!(
            matches!(
                store.claim(&tenant, namespace, &key).await.unwrap(),
                IdempotencyClaim::NewClaim
            ),
            "scope ({tenant:?}, {namespace:?}) must not see another scope's entry"
        );
    }
}

/// Many concurrent callers racing on one key produce exactly one `NewClaim`.
pub async fn exactly_one_concurrent_winner(store: Store) {
    const CALLERS: usize = 16;
    let (t, key) = (unique("t"), unique("k"));
    let tasks: Vec<_> = (0..CALLERS)
        .map(|_| {
            let (store, t, key) = (store.clone(), t.clone(), key.clone());
            tokio::spawn(async move { store.claim(&t, "ns", &key).await.unwrap() })
        })
        .collect();
    let mut winners = 0;
    for task in tasks {
        if matches!(task.await.unwrap(), IdempotencyClaim::NewClaim) {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one caller may win the claim");
}

/// Cleanup removes only expired entries; live in-flight and completed entries survive.
pub async fn cleanup_keeps_live_entries(store: Store) {
    let (t, in_flight, complete) = (unique("t"), unique("k"), unique("k"));
    store.claim(&t, "ns", &in_flight).await.unwrap();
    store.claim(&t, "ns", &complete).await.unwrap();
    store
        .complete_record(&t, "ns", &complete, None)
        .await
        .unwrap();
    store.cleanup_expired().await.unwrap();
    assert!(matches!(
        store.claim(&t, "ns", &in_flight).await.unwrap(),
        IdempotencyClaim::InFlight
    ));
    assert!(matches!(
        store.claim(&t, "ns", &complete).await.unwrap(),
        IdempotencyClaim::Completed(None)
    ));
}
