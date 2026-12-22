// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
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

//! Behavior every [`LockManager`] backend must satisfy.
//!
//! Each backend's tests run these against a manager, so memory, SQLite, PostgreSQL, Redis and
//! DynamoDB agree on semantics. Tenants and keys are unique per call, so a shared persistent
//! backend can be reused across runs.

use crate::locks::{
    AcquireLockOptions, LockError, LockManager, ReleaseLockOptions, RenewLockOptions,
};
use plexspaces_common::{RequestContext, RequestContextExt};
use std::sync::Arc;

pub type Manager = Arc<dyn LockManager>;

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", ulid::Ulid::new())
}

fn ctx(tenant: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
}

fn acquire(key: &str, holder: &str) -> AcquireLockOptions {
    AcquireLockOptions {
        lock_key: key.to_string(),
        holder_id: holder.to_string(),
        lease_duration_secs: 30,
        ..Default::default()
    }
}

fn renew(key: &str, holder: &str, version: &str) -> RenewLockOptions {
    RenewLockOptions {
        lock_key: key.to_string(),
        holder_id: holder.to_string(),
        version: version.to_string(),
        lease_duration_secs: 60,
        ..Default::default()
    }
}

fn release(key: &str, holder: &str, version: &str, delete: bool) -> ReleaseLockOptions {
    ReleaseLockOptions {
        lock_key: key.to_string(),
        holder_id: holder.to_string(),
        version: version.to_string(),
        delete_lock: delete,
    }
}

/// Every operation refuses a context without a tenant, with the typed error, and stores nothing.
pub async fn empty_tenant_is_refused(manager: Manager) {
    let (none, key) = (ctx(""), unique("k"));
    let refused = |what: &str, result: Result<(), LockError>| {
        assert!(
            matches!(result, Err(LockError::TenantRequired)),
            "{what}: {result:?}"
        );
    };
    refused(
        "try_acquire_lock",
        manager
            .try_acquire_lock(&none, acquire(&key, "h"))
            .await
            .map(drop),
    );
    refused(
        "acquire_lock",
        manager
            .acquire_lock(&none, acquire(&key, "h"))
            .await
            .map(drop),
    );
    refused(
        "renew_lock",
        manager
            .renew_lock(&none, renew(&key, "h", "v"))
            .await
            .map(drop),
    );
    refused(
        "release_lock",
        manager
            .release_lock(&none, release(&key, "h", "v", true))
            .await,
    );
    refused("get_lock", manager.get_lock(&none, &key).await.map(drop));
}

/// The system scope (an admin context without a tenant) holds locks of its own, apart from the
/// tenants' even when the key is the same.
pub async fn the_system_scope_has_its_own_lock_space(manager: Manager) {
    let (system, tenant, key) = (
        RequestContext::system_admin(),
        ctx(&unique("tenant")),
        unique("k"),
    );
    manager
        .try_acquire_lock(&system, acquire(&key, "node-process"))
        .await
        .unwrap();

    let held = manager
        .get_lock(&system, &key)
        .await
        .unwrap()
        .expect("the system scope holds it");
    assert_eq!(held.holder_id, "node-process");
    assert!(
        manager.get_lock(&tenant, &key).await.unwrap().is_none(),
        "no tenant sees it"
    );
}

/// Acquiring creates a lock that `get_lock` returns; a different holder is refused, naming the
/// current holder; the same holder gets the existing lock back unchanged.
pub async fn acquire_and_contend(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));

    let lock = manager
        .acquire_lock(&ctx, acquire(&key, "node-1"))
        .await
        .unwrap();
    assert_eq!(
        (lock.lock_key.as_str(), lock.holder_id.as_str()),
        (key.as_str(), "node-1")
    );
    assert!(lock.locked && !lock.version.is_empty());

    let fetched = manager
        .get_lock(&ctx, &key)
        .await
        .unwrap()
        .expect("lock exists");
    assert_eq!(
        (fetched.holder_id, fetched.version),
        ("node-1".to_string(), lock.version.clone())
    );

    assert!(matches!(
        manager.acquire_lock(&ctx, acquire(&key, "node-2")).await,
        Err(LockError::LockAlreadyHeld(holder)) if holder == "node-1"
    ));

    let again = manager
        .acquire_lock(&ctx, acquire(&key, "node-1"))
        .await
        .unwrap();
    assert_eq!(
        again.version, lock.version,
        "same-holder acquire is idempotent"
    );
}

/// Renewing extends the lease under a new version; only the holder may renew; unknown locks are
/// not found.
pub async fn renew_rules(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let lock = manager
        .acquire_lock(&ctx, acquire(&key, "node-1"))
        .await
        .unwrap();

    let renewed = manager
        .renew_lock(&ctx, renew(&key, "node-1", &lock.version))
        .await
        .unwrap();
    assert_ne!(renewed.version, lock.version);
    assert_eq!(renewed.lease_duration_secs, 60);

    assert!(matches!(
        manager.renew_lock(&ctx, renew(&key, "node-2", &renewed.version)).await,
        Err(LockError::InvalidHolderId(holder)) if holder == "node-1"
    ));
    assert!(matches!(
        manager
            .renew_lock(&ctx, renew("missing", "node-1", "v"))
            .await,
        Err(LockError::LockNotFound(_))
    ));
}

/// Releasing needs the holder and the current version, removes the lock, and frees it for others.
pub async fn release_rules(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let lock = manager
        .acquire_lock(&ctx, acquire(&key, "node-1"))
        .await
        .unwrap();

    assert!(matches!(
        manager.release_lock(&ctx, release(&key, "node-2", &lock.version, true)).await,
        Err(LockError::InvalidHolderId(holder)) if holder == "node-1"
    ));
    assert!(matches!(
        manager.release_lock(&ctx, release(&key, "node-1", "stale", true)).await,
        Err(LockError::VersionMismatch { expected, .. }) if expected == lock.version
    ));
    assert!(matches!(
        manager
            .release_lock(&ctx, release("missing", "node-1", "v", true))
            .await,
        Err(LockError::LockNotFound(_))
    ));

    manager
        .release_lock(&ctx, release(&key, "node-1", &lock.version, true))
        .await
        .unwrap();
    assert!(manager.get_lock(&ctx, &key).await.unwrap().is_none());
    manager
        .acquire_lock(&ctx, acquire(&key, "node-2"))
        .await
        .unwrap();
}

/// Metadata supplied at acquire time is returned with the lock.
pub async fn metadata_round_trips(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let mut options = acquire(&key, "node-1");
    options.metadata.insert("purpose".into(), "leader".into());

    manager.acquire_lock(&ctx, options).await.unwrap();

    let fetched = manager.get_lock(&ctx, &key).await.unwrap().unwrap();
    assert_eq!(
        fetched.metadata.get("purpose").map(String::as_str),
        Some("leader")
    );
}

/// The same key in different tenants or namespaces is independent, including names that would
/// collide under naive key concatenation.
pub async fn scopes_are_isolated(manager: Manager) {
    let (key, tenant) = (unique("k"), unique("t"));
    let independent = [
        RequestContext::new_without_auth(format!("{tenant}-a"), "ns".into()),
        RequestContext::new_without_auth(format!("{tenant}-b"), "ns".into()),
        RequestContext::new_without_auth(format!("{tenant}-a"), "other".into()),
    ];
    for (i, ctx) in independent.iter().enumerate() {
        manager
            .acquire_lock(ctx, acquire(&key, &format!("holder-{i}")))
            .await
            .unwrap_or_else(|e| panic!("scope {i} should be independent: {e}"));
    }

    // Names that collide under naive `tenant:namespace:key` concatenation stay separate.
    let hostile_key = unique("hk");
    for (a, b) in [(("x#y", "z"), ("x", "y#z")), (("x:y", "z"), ("x", "y:z"))] {
        let first = RequestContext::new_without_auth(a.0.into(), a.1.into());
        let second = RequestContext::new_without_auth(b.0.into(), b.1.into());
        manager
            .acquire_lock(&first, acquire(&hostile_key, "a"))
            .await
            .unwrap();
        assert!(manager
            .get_lock(&second, &hostile_key)
            .await
            .unwrap()
            .is_none());
        manager
            .acquire_lock(&second, acquire(&hostile_key, "b"))
            .await
            .unwrap();
        manager
            .release_lock(
                &first,
                release(
                    &hostile_key,
                    "a",
                    &manager
                        .get_lock(&first, &hostile_key)
                        .await
                        .unwrap()
                        .unwrap()
                        .version,
                    true,
                ),
            )
            .await
            .unwrap();
        let version = manager
            .get_lock(&second, &hostile_key)
            .await
            .unwrap()
            .unwrap()
            .version;
        manager
            .release_lock(&second, release(&hostile_key, "b", &version, true))
            .await
            .unwrap();
    }
}

/// With many contenders for one lock, exactly one wins and the rest see it held.
pub async fn one_winner_among_concurrent_acquirers(manager: Manager) {
    let (tenant, key) = (unique("t"), unique("k"));
    let attempts: Vec<_> = (0..8)
        .map(|i| {
            let manager = Arc::clone(&manager);
            let (tenant, key) = (tenant.clone(), key.clone());
            tokio::spawn(async move {
                manager
                    .acquire_lock(&ctx(&tenant), acquire(&key, &format!("node-{i}")))
                    .await
            })
        })
        .collect();

    let mut winners = 0;
    for attempt in attempts {
        match attempt.await.unwrap() {
            Ok(_) => winners += 1,
            Err(LockError::LockAlreadyHeld(_)) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert_eq!(winners, 1);
}

/// `acquire_lock` waits for a holder to release when given wait time, and gives up with
/// `LockAlreadyHeld` when the wait runs out.
pub async fn acquire_waits_for_release(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let held = manager
        .acquire_lock(&ctx, acquire(&key, "node-1"))
        .await
        .unwrap();

    let waiter = {
        let (manager, ctx, key) = (Arc::clone(&manager), ctx.clone(), key.clone());
        tokio::spawn(async move {
            let mut options = acquire(&key, "node-2");
            options.additional_wait_time_ms = 10_000;
            options.refresh_period_ms = 20;
            manager.acquire_lock(&ctx, options).await
        })
    };
    tokio::task::yield_now().await;
    manager
        .release_lock(&ctx, release(&key, "node-1", &held.version, true))
        .await
        .unwrap();
    assert_eq!(waiter.await.unwrap().unwrap().holder_id, "node-2");

    let mut brief = acquire(&key, "node-3");
    brief.additional_wait_time_ms = 60;
    brief.refresh_period_ms = 20;
    assert!(matches!(
        manager.acquire_lock(&ctx, brief).await,
        Err(LockError::LockAlreadyHeld(holder)) if holder == "node-2"
    ));
}

/// A lock whose lease has lapsed can be taken by another holder. A zero-second lease is lapsed
/// from the start, so no test waits for the clock.
pub async fn expired_lock_can_be_taken_over(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let mut lapsed = acquire(&key, "node-1");
    lapsed.lease_duration_secs = 0;
    manager.acquire_lock(&ctx, lapsed).await.unwrap();

    let lock = manager
        .try_acquire_lock(&ctx, acquire(&key, "node-2"))
        .await
        .unwrap();
    assert_eq!(lock.holder_id, "node-2");
}

/// Metadata belongs to one holding: renewing with no metadata keeps it, renewing with metadata
/// replaces it, and a later holder starts from empty metadata. A released lock cannot be renewed.
pub async fn metadata_follows_the_holding(manager: Manager) {
    let (ctx, key) = (ctx(&unique("t")), unique("k"));
    let mut options = acquire(&key, "node-1");
    options.metadata.insert("purpose".into(), "leader".into());
    let lock = manager.acquire_lock(&ctx, options).await.unwrap();

    let kept = manager
        .renew_lock(&ctx, renew(&key, "node-1", &lock.version))
        .await
        .unwrap();
    assert_eq!(
        kept.metadata.get("purpose").map(String::as_str),
        Some("leader")
    );

    let mut replacement = renew(&key, "node-1", &kept.version);
    replacement
        .metadata
        .insert("purpose".into(), "follower".into());
    let replaced = manager.renew_lock(&ctx, replacement).await.unwrap();
    assert_eq!(
        replaced.metadata.get("purpose").map(String::as_str),
        Some("follower")
    );

    manager
        .release_lock(&ctx, release(&key, "node-1", &replaced.version, false))
        .await
        .unwrap();
    assert!(matches!(
        manager
            .renew_lock(&ctx, renew(&key, "node-1", &replaced.version))
            .await,
        Err(LockError::LockExpired(expired)) if expired == key
    ));

    let next = manager
        .acquire_lock(&ctx, acquire(&key, "node-2"))
        .await
        .unwrap();
    assert!(
        next.metadata.is_empty(),
        "metadata must not leak between holders"
    );
}

/// Runs every scenario.
pub async fn all(manager: Manager) {
    empty_tenant_is_refused(Arc::clone(&manager)).await;
    the_system_scope_has_its_own_lock_space(Arc::clone(&manager)).await;
    acquire_and_contend(Arc::clone(&manager)).await;
    renew_rules(Arc::clone(&manager)).await;
    release_rules(Arc::clone(&manager)).await;
    metadata_round_trips(Arc::clone(&manager)).await;
    metadata_follows_the_holding(Arc::clone(&manager)).await;
    scopes_are_isolated(Arc::clone(&manager)).await;
    one_winner_among_concurrent_acquirers(Arc::clone(&manager)).await;
    acquire_waits_for_release(Arc::clone(&manager)).await;
    expired_lock_can_be_taken_over(manager).await;
}
