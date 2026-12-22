// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

use super::*;
use crate::mailbox::in_memory_idempotency_store::InMemoryIdempotencyStore;
use async_trait::async_trait;
use bytes::Bytes;
use plexspaces_service_traits::{IdempotencyError, IdempotencyResult};
use std::time::Duration;

fn dedup() -> Deduplicator {
    let store = Arc::new(InMemoryIdempotencyStore::new(100, Duration::from_secs(60)));
    Deduplicator::new(store, "t".into(), "ns".into(), "actor-a".into())
}

#[tokio::test]
async fn first_claim_wins_and_repeat_is_duplicate_before_and_after_completion() {
    let d = dedup();
    assert_eq!(d.claim("k").await, Admission::Claimed);
    assert_eq!(
        d.claim("k").await,
        Admission::Duplicate,
        "in-flight duplicates are skipped"
    );
    d.complete("k").await;
    assert_eq!(
        d.claim("k").await,
        Admission::Duplicate,
        "completed duplicates are skipped"
    );
}

#[tokio::test]
async fn distinct_keys_are_independent() {
    let d = dedup();
    assert_eq!(d.claim("a").await, Admission::Claimed);
    assert_eq!(d.claim("b").await, Admission::Claimed);
}

#[tokio::test]
async fn abort_lets_the_next_sender_claim_the_key() {
    let d = dedup();
    assert_eq!(d.claim("k").await, Admission::Claimed);
    d.abort("k").await;
    assert_eq!(d.claim("k").await, Admission::Claimed);
}

#[tokio::test]
async fn only_a_completed_key_counts_as_completed() {
    let d = dedup();
    assert!(!d.is_completed("k").await, "unknown key");
    d.complete("k").await;
    assert!(
        !d.is_completed("k").await,
        "completing a key nobody claimed records nothing"
    );
    assert_eq!(d.claim("k").await, Admission::Claimed);
    assert!(!d.is_completed("k").await, "in flight is not completed");
    d.complete("k").await;
    assert!(d.is_completed("k").await);
}

#[tokio::test]
async fn checking_for_completion_leaves_no_record_behind() {
    let d = dedup();
    assert!(!d.is_completed("never-seen").await);
    // A record created by the check would make this retry look like a duplicate.
    assert_eq!(d.claim("never-seen").await, Admission::Claimed);
}

#[tokio::test]
async fn the_same_client_key_is_independent_per_mailbox() {
    let store: Arc<dyn IdempotencyStore> =
        Arc::new(InMemoryIdempotencyStore::new(100, Duration::from_secs(60)));
    let a = Deduplicator::new(store.clone(), "t".into(), "ns".into(), "actor-a".into());
    let b = Deduplicator::new(store.clone(), "t".into(), "ns".into(), "actor-b".into());
    assert_eq!(a.claim("order-1").await, Admission::Claimed);
    assert_eq!(
        b.claim("order-1").await,
        Admission::Claimed,
        "B must not see A's key as a duplicate"
    );
    assert_eq!(a.claim("order-1").await, Admission::Duplicate);
    a.complete("order-1").await;
    assert!(a.is_completed("order-1").await);
    assert!(
        !b.is_completed("order-1").await,
        "A completing its copy does not complete B's"
    );
    b.abort("order-1").await;
    assert!(
        a.is_completed("order-1").await,
        "B aborting does not touch A's completed key"
    );
}

#[test]
fn store_keys_of_different_mailbox_and_key_pairs_never_collide() {
    // Without the length prefix both pairs would join to "a:b:c".
    assert_ne!(
        idempotency_store_key("a", "b:c"),
        idempotency_store_key("a:b", "c")
    );
    assert_ne!(
        idempotency_store_key("", "x"),
        idempotency_store_key("x", "")
    );
    assert_eq!(idempotency_store_key("m", "k"), "1:m:k");
}

struct BrokenStore;

#[async_trait]
impl IdempotencyStore for BrokenStore {
    async fn claim(&self, _: &str, _: &str, _: &str) -> IdempotencyResult<IdempotencyClaim> {
        Err(IdempotencyError::Storage("down".into()))
    }
    async fn peek(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> IdempotencyResult<Option<IdempotencyStatus>> {
        Err(IdempotencyError::Storage("down".into()))
    }
    async fn complete_record(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<Bytes>,
    ) -> IdempotencyResult<()> {
        Err(IdempotencyError::Storage("down".into()))
    }
    async fn abort_record(&self, _: &str, _: &str, _: &str) -> IdempotencyResult<()> {
        Err(IdempotencyError::Storage("down".into()))
    }
    async fn cleanup_expired(&self) -> IdempotencyResult<usize> {
        Ok(0)
    }
}

#[tokio::test]
async fn store_failure_degrades_to_untracked_delivery() {
    let d = Deduplicator::new(
        Arc::new(BrokenStore),
        "t".into(),
        "ns".into(),
        "actor-a".into(),
    );
    assert_eq!(d.claim("k").await, Admission::Untracked);
    assert!(!d.is_completed("k").await);
    d.complete("k").await;
    d.abort("k").await;
}
