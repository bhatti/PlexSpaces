// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Short-lived cache of API token revocation status.
//!
//! Every authenticated request that carries an API token (a `jti` claim) asks the repository
//! whether the token is revoked. [`RevocationCachingTokenRepository`] wraps the real repository
//! and answers repeated questions about the same token from memory for a few seconds, so the
//! check does not cost a database round trip per RPC.
//!
//! ## Guarantees
//! - A revocation made through this node's repository is visible immediately: `revoke` records
//!   the token as revoked in the cache.
//! - A revocation made on another node, or directly in the database, is visible after at most
//!   the TTL. That is the staleness this cache adds; keep the TTL short.
//! - Only successful lookups are cached. A repository error is returned as is and never turns
//!   into a cached "not revoked", so the caller can fail closed.
//! - The cache is bounded: when full it drops expired entries and, if that frees nothing, it
//!   simply stops caching new tokens until entries expire.
//!
//! Time comes from the injected [`Clock`], so expiry is testable without waiting.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_common::{Clock, RequestContext};
use plexspaces_proto::security::v1::ApiToken;

use super::api_token_repository::{ApiTokenRepository, ApiTokenRepositoryError};

/// How long a revocation status is trusted.
pub const DEFAULT_REVOCATION_CACHE_TTL: Duration = Duration::from_secs(5);

/// Most tokens whose status is cached at once.
pub const DEFAULT_REVOCATION_CACHE_CAPACITY: usize = 10_000;

struct CachedStatus {
    revoked: bool,
    expires_at_ms: i64,
}

/// An [`ApiTokenRepository`] that caches `is_revoked` answers (see the module docs).
pub struct RevocationCachingTokenRepository {
    inner: Arc<dyn ApiTokenRepository>,
    clock: Arc<dyn Clock>,
    ttl_ms: i64,
    capacity: usize,
    entries: Mutex<HashMap<String, CachedStatus>>,
}

impl RevocationCachingTokenRepository {
    /// Caches the answers of `inner` for `ttl`, for at most `capacity` tokens at a time.
    pub fn new(
        inner: Arc<dyn ApiTokenRepository>,
        clock: Arc<dyn Clock>,
        ttl: Duration,
        capacity: usize,
    ) -> Self {
        Self {
            inner,
            clock,
            ttl_ms: i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX),
            capacity,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn lookup(&self, token_id: &str, now_ms: i64) -> Option<bool> {
        let entries = self.entries.lock().ok()?;
        entries
            .get(token_id)
            .filter(|status| now_ms < status.expires_at_ms)
            .map(|status| status.revoked)
    }

    fn store(&self, token_id: &str, revoked: bool, now_ms: i64) {
        // A poisoned lock only costs the cache, never correctness: lookups then miss.
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        // A revocation is permanent, so a "not revoked" answer may never replace one: a read
        // that started before the revocation can finish after it.
        if !revoked && entries.get(token_id).is_some_and(|status| status.revoked) {
            return;
        }
        if entries.len() >= self.capacity && !entries.contains_key(token_id) {
            entries.retain(|_, status| now_ms < status.expires_at_ms);
            if entries.len() >= self.capacity {
                return;
            }
        }
        entries.insert(
            token_id.to_string(),
            CachedStatus {
                revoked,
                expires_at_ms: now_ms.saturating_add(self.ttl_ms),
            },
        );
    }
}

#[async_trait]
impl ApiTokenRepository for RevocationCachingTokenRepository {
    async fn create(&self, token: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError> {
        self.inner.create(token).await
    }

    async fn is_revoked(&self, token_id: &str) -> Result<bool, ApiTokenRepositoryError> {
        let now_ms = self.clock.now_ms();
        if let Some(revoked) = self.lookup(token_id, now_ms) {
            return Ok(revoked);
        }
        let revoked = self.inner.is_revoked(token_id).await?;
        self.store(token_id, revoked, now_ms);
        Ok(revoked)
    }

    async fn record_use(&self, token_id: &str) -> Result<(), ApiTokenRepositoryError> {
        self.inner.record_use(token_id).await
    }

    async fn revoke(
        &self,
        ctx: &RequestContext,
        token_id: &str,
    ) -> Result<(), ApiTokenRepositoryError> {
        self.inner.revoke(ctx, token_id).await?;
        self.store(token_id, true, self.clock.now_ms());
        Ok(())
    }

    async fn list_for_user(
        &self,
        user_id: &str,
        offset: i32,
        limit: i32,
    ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError> {
        self.inner.list_for_user(user_id, offset, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::{ManualClock, RequestContextExt};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Counts lookups and can be told to fail or to report a token as revoked.
    #[derive(Default)]
    struct FakeRepository {
        lookups: AtomicUsize,
        uses: AtomicUsize,
        revoked: AtomicBool,
        failing: AtomicBool,
        /// When set, a lookup reads its answer, signals `entered` and waits for `release`
        /// before returning it: a read that is in flight while a revocation happens.
        stall: AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl ApiTokenRepository for FakeRepository {
        async fn create(&self, _token: &ApiToken) -> Result<ApiToken, ApiTokenRepositoryError> {
            Ok(ApiToken::default())
        }

        async fn is_revoked(&self, _token_id: &str) -> Result<bool, ApiTokenRepositoryError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(ApiTokenRepositoryError::Database("down".into()));
            }
            let answer = self.revoked.load(Ordering::SeqCst);
            if self.stall.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(answer)
        }

        async fn record_use(&self, _token_id: &str) -> Result<(), ApiTokenRepositoryError> {
            self.uses.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn revoke(
            &self,
            _ctx: &RequestContext,
            _token_id: &str,
        ) -> Result<(), ApiTokenRepositoryError> {
            self.revoked.store(true, Ordering::SeqCst);
            Ok(())
        }

        async fn list_for_user(
            &self,
            _user_id: &str,
            _offset: i32,
            _limit: i32,
        ) -> Result<(Vec<ApiToken>, i32), ApiTokenRepositoryError> {
            Ok((vec![], 0))
        }
    }

    fn cache(
        capacity: usize,
    ) -> (
        Arc<FakeRepository>,
        Arc<ManualClock>,
        RevocationCachingTokenRepository,
    ) {
        let inner = Arc::new(FakeRepository::default());
        let clock = Arc::new(ManualClock::new());
        let cache = RevocationCachingTokenRepository::new(
            inner.clone(),
            clock.clone(),
            Duration::from_secs(5),
            capacity,
        );
        (inner, clock, cache)
    }

    #[tokio::test]
    async fn repeated_lookups_within_the_ttl_hit_the_repository_once() {
        let (inner, clock, cache) = cache(10);
        assert!(!cache.is_revoked("t1").await.unwrap());
        clock.advance(Duration::from_secs(4));
        assert!(!cache.is_revoked("t1").await.unwrap());
        assert_eq!(inner.lookups.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn record_use_reaches_the_repository() {
        let (inner, _clock, cache) = cache(10);
        cache.record_use("t1").await.unwrap();
        assert_eq!(inner.uses.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_revocation_elsewhere_is_seen_once_the_ttl_has_passed() {
        let (inner, clock, cache) = cache(10);
        assert!(!cache.is_revoked("t1").await.unwrap());
        inner.revoked.store(true, Ordering::SeqCst);
        assert!(
            !cache.is_revoked("t1").await.unwrap(),
            "stale within the TTL"
        );
        clock.advance(Duration::from_secs(5));
        assert!(cache.is_revoked("t1").await.unwrap());
    }

    #[tokio::test]
    async fn revoking_through_the_cache_takes_effect_immediately() {
        let (_inner, _clock, cache) = cache(10);
        assert!(!cache.is_revoked("t1").await.unwrap());
        let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
        cache.revoke(&ctx, "t1").await.unwrap();
        assert!(cache.is_revoked("t1").await.unwrap());
    }

    #[tokio::test]
    async fn a_stale_in_flight_read_never_overwrites_a_fresh_revocation() {
        let (inner, clock, cache) = cache(10);
        let cache = Arc::new(cache);
        inner.stall.store(true, Ordering::SeqCst);

        let reader = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.is_revoked("t1").await })
        };
        // The reader now holds the pre-revocation answer "not revoked".
        inner.entered.notified().await;
        let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
        cache.revoke(&ctx, "t1").await.unwrap();
        inner.release.notify_one();
        assert!(
            !reader.await.unwrap().unwrap(),
            "the stale read returns what it read"
        );

        assert_eq!(
            cache.lookup("t1", clock.now_ms()),
            Some(true),
            "the cached status stays revoked"
        );
    }

    #[tokio::test]
    async fn errors_are_returned_and_never_cached_as_not_revoked() {
        let (inner, _clock, cache) = cache(10);
        inner.failing.store(true, Ordering::SeqCst);
        for _ in 0..2 {
            assert!(matches!(
                cache.is_revoked("t1").await,
                Err(ApiTokenRepositoryError::Database(m)) if m == "down"
            ));
        }
        inner.failing.store(false, Ordering::SeqCst);
        inner.revoked.store(true, Ordering::SeqCst);
        assert!(
            cache.is_revoked("t1").await.unwrap(),
            "no stale 'not revoked' from the outage"
        );
    }

    #[tokio::test]
    async fn a_full_cache_stays_bounded_and_still_answers_correctly() {
        let (inner, clock, cache) = cache(2);
        for id in ["a", "b", "c"] {
            assert!(!cache.is_revoked(id).await.unwrap());
        }
        assert_eq!(cache.entries.lock().unwrap().len(), 2);
        // "c" was not cached, so it is looked up again; cached ones are not.
        let before = inner.lookups.load(Ordering::SeqCst);
        cache.is_revoked("a").await.unwrap();
        cache.is_revoked("c").await.unwrap();
        assert_eq!(inner.lookups.load(Ordering::SeqCst), before + 1);
        // Expired entries make room for new tokens.
        clock.advance(Duration::from_secs(6));
        cache.is_revoked("c").await.unwrap();
        assert!(cache.entries.lock().unwrap().contains_key("c"));
        assert!(cache.entries.lock().unwrap().len() <= 2);
    }
}
