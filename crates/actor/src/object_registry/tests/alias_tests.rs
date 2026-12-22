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

//! Unique-alias registration and the alias cache.

use super::*;

#[tokio::test]
async fn test_register_with_unique_alias_succeeds_on_first_registration() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg = create_test_registration("actor-x", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:worker:ns:t1".to_string();

    let result = registry
        .register_with_unique_alias(&ctx, reg, true)
        .await
        .unwrap();

    assert!(matches!(result, RegisterResult::Registered));

    // Lookup by alias should find it
    let found = registry
        .lookup_by_alias(&ctx, "Counter:worker:ns:t1")
        .await
        .unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().object_id, "actor-x");
}

#[tokio::test]
async fn test_register_with_unique_alias_conflicts_with_healthy_instance() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let alias = "Counter:worker:ns:t1";
    let mut reg1 = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg1.alias = alias.to_string();
    reg1.grpc_address = "http://node1:8000".to_string();
    registry
        .register_with_unique_alias(&ctx, reg1, true)
        .await
        .unwrap();

    // Second registration with same alias while first is HEALTHY → conflict
    let mut reg2 = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    reg2.alias = alias.to_string();
    let result = registry
        .register_with_unique_alias(&ctx, reg2, true)
        .await
        .unwrap();

    match result {
        RegisterResult::AlreadyExists {
            grpc_address,
            object_id,
        } => {
            assert_eq!(object_id, "actor-1");
            assert_eq!(grpc_address, "http://node1:8000");
        }
        RegisterResult::Registered => panic!("expected AlreadyExists"),
    }
}

#[tokio::test]
async fn test_register_with_unique_alias_replaces_dead_instance() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let alias = "Counter:worker:ns:t1";
    let mut reg1 = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg1.alias = alias.to_string();
    reg1.max_heartbeat_failures = 1;
    registry
        .register_with_unique_alias(&ctx, reg1, true)
        .await
        .unwrap();

    // Kill the instance
    registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();

    // New registration with same alias should succeed (stale instance removed)
    let mut reg2 = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    reg2.alias = alias.to_string();
    let result = registry
        .register_with_unique_alias(&ctx, reg2, true)
        .await
        .unwrap();

    assert!(matches!(result, RegisterResult::Registered));

    // Lookup should find new instance
    let found = registry.lookup_by_alias(&ctx, alias).await.unwrap();
    assert!(found.is_some());
    assert_eq!(found.unwrap().object_id, "actor-2");
}

#[tokio::test]
async fn test_register_without_enforce_unique_skips_app_level_check() {
    // enforce_unique=false skips the app-level conflict check.
    // Two registrations with NO alias, or with distinct aliases, both succeed.
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    let mut reg1 = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg1.alias = "Counter:worker-1:ns:t1".to_string();
    let result1 = registry
        .register_with_unique_alias(&ctx, reg1, false)
        .await
        .unwrap();
    assert!(matches!(result1, RegisterResult::Registered));

    let mut reg2 = create_test_registration("actor-2", ObjectType::ObjectTypeActor);
    reg2.alias = "Counter:worker-2:ns:t1".to_string();
    let result2 = registry
        .register_with_unique_alias(&ctx, reg2, false)
        .await
        .unwrap();
    assert!(matches!(result2, RegisterResult::Registered));
}

// ── Stale-heartbeat scan tests (formerly heartbeat_monitor tests) ─────────

#[tokio::test]
async fn test_alias_cache_hit_on_second_lookup() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());

    let mut reg = create_test_registration("actor-cached", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:worker:ns1:t1".to_string();
    registry.register(&ctx, reg).await.unwrap();

    // First call: cache miss, goes to DB.
    let r1 = registry
        .lookup_by_alias(&ctx, "Counter:worker:ns1:t1")
        .await
        .unwrap();
    assert!(r1.is_some());

    // Second call: cache hit (no DB read, same result).
    let r2 = registry
        .lookup_by_alias(&ctx, "Counter:worker:ns1:t1")
        .await
        .unwrap();
    assert_eq!(r1.unwrap().object_id, r2.unwrap().object_id);
}

#[tokio::test]
async fn test_alias_cache_invalidated_on_unregister() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());

    let mut reg = create_test_registration("actor-evict", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:evict:ns1:t1".to_string();
    registry.register(&ctx, reg).await.unwrap();

    // Populate cache.
    let r = registry
        .lookup_by_alias(&ctx, "Counter:evict:ns1:t1")
        .await
        .unwrap();
    assert!(r.is_some());

    // Unregister removes from DB and evicts from cache.
    registry
        .unregister(&ctx, ObjectType::ObjectTypeActor, "actor-evict")
        .await
        .unwrap();

    // Next lookup must miss — returns None from DB (not stale cache).
    let after = registry
        .lookup_by_alias(&ctx, "Counter:evict:ns1:t1")
        .await
        .unwrap();
    assert!(after.is_none());
}

#[tokio::test]
async fn test_alias_cache_invalidated_on_register_update() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());

    let mut reg = create_test_registration("actor-update", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:update:ns1:t1".to_string();
    registry.register(&ctx, reg).await.unwrap();

    // Populate cache.
    registry
        .lookup_by_alias(&ctx, "Counter:update:ns1:t1")
        .await
        .unwrap();

    // Re-register with updated grpc_address (upsert).
    let mut reg2 = create_test_registration("actor-update", ObjectType::ObjectTypeActor);
    reg2.alias = "Counter:update:ns1:t1".to_string();
    reg2.grpc_address = "http://new-node:9000".to_string();
    registry.register(&ctx, reg2).await.unwrap();

    // Cache was evicted on register; next lookup fetches fresh data.
    let updated = registry
        .lookup_by_alias(&ctx, "Counter:update:ns1:t1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.grpc_address, "http://new-node:9000");
}

#[tokio::test]
async fn alias_cache_is_not_shared_across_tenants() {
    let registry = new_registry().await;
    let owner = RequestContext::new_without_auth("t1".into(), "ns1".into());
    let other = RequestContext::new_without_auth("t2".into(), "ns1".into());

    let mut reg = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:shared:ns1:t1".to_string();
    registry.register(&owner, reg).await.unwrap();

    // Warm the cache as the owner, then ask for the same alias as another tenant.
    assert!(registry
        .lookup_by_alias(&owner, "Counter:shared:ns1:t1")
        .await
        .unwrap()
        .is_some());
    assert!(registry
        .lookup_by_alias(&other, "Counter:shared:ns1:t1")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn cached_alias_miss_is_refreshed_after_registration() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());

    assert!(registry
        .lookup_by_alias(&ctx, "Counter:late:ns1:t1")
        .await
        .unwrap()
        .is_none());

    let mut reg = create_test_registration("actor-late", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:late:ns1:t1".to_string();
    registry.register(&ctx, reg).await.unwrap();

    let found = registry
        .lookup_by_alias(&ctx, "Counter:late:ns1:t1")
        .await
        .unwrap();
    assert_eq!(found.unwrap().object_id, "actor-late");
}

#[tokio::test]
async fn record_heartbeat_failure_evicts_the_cached_alias() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
    let mut reg = create_test_registration("actor-hb", ObjectType::ObjectTypeActor);
    reg.alias = "Counter:hb:ns1:t1".to_string();
    reg.max_heartbeat_failures = 1;
    registry.register(&ctx, reg).await.unwrap();
    registry
        .lookup_by_alias(&ctx, "Counter:hb:ns1:t1")
        .await
        .unwrap();

    registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-hb")
        .await
        .unwrap();

    let found = registry
        .lookup_by_alias(&ctx, "Counter:hb:ns1:t1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.health_status, HealthStatus::HealthStatusDead as i32);
}

/// A cached alias never serves stale health, whichever way the health changed.
#[tokio::test]
async fn a_cached_alias_reports_the_current_health_after_every_kind_of_change() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
    let alias = "Counter:fresh:ns1:t1";
    let mut reg = create_test_registration("actor-fresh", ObjectType::ObjectTypeActor);
    reg.alias = alias.to_string();
    reg.node_id = "node-9".to_string();
    reg.max_heartbeat_failures = 3;
    registry.register(&ctx, reg).await.unwrap();
    let health = || async {
        registry
            .lookup_by_alias(&ctx, alias)
            .await
            .unwrap()
            .unwrap()
            .health_status
    };
    assert_eq!(
        health().await,
        HealthStatus::HealthStatusHealthy as i32,
        "warms the cache"
    );

    registry
        .record_heartbeat_failure(&ctx, ObjectType::ObjectTypeActor, "actor-fresh")
        .await
        .unwrap();
    assert_eq!(health().await, HealthStatus::HealthStatusDegraded as i32);

    registry
        .heartbeat(&ctx, ObjectType::ObjectTypeActor, "actor-fresh")
        .await
        .unwrap();
    assert_eq!(health().await, HealthStatus::HealthStatusHealthy as i32);

    registry
        .update_health_status(
            &ctx,
            ObjectType::ObjectTypeActor,
            "actor-fresh",
            HealthStatus::HealthStatusStopping,
        )
        .await
        .unwrap();
    assert_eq!(health().await, HealthStatus::HealthStatusStopping as i32);

    registry
        .update_health_status(
            &ctx,
            ObjectType::ObjectTypeActor,
            "actor-fresh",
            HealthStatus::HealthStatusHealthy,
        )
        .await
        .unwrap();
    assert_eq!(health().await, HealthStatus::HealthStatusHealthy as i32);
    registry
        .mark_objects_dead_by_node(&RequestContext::system_admin(), "node-9")
        .await
        .unwrap();
    assert_eq!(health().await, HealthStatus::HealthStatusDead as i32);
}

#[tokio::test]
async fn an_alias_whose_holder_was_deleted_behind_the_cache_is_a_miss() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
    let alias = "Counter:gone:ns1:t1";
    let mut reg = create_test_registration("actor-gone", ObjectType::ObjectTypeActor);
    reg.alias = alias.to_string();
    registry.register(&ctx, reg).await.unwrap();
    assert!(registry
        .lookup_by_alias(&ctx, alias)
        .await
        .unwrap()
        .is_some());

    // Deleted through the repository, as another node's registry instance would.
    registry
        .repository
        .delete(&ctx, ObjectType::ObjectTypeActor, "actor-gone")
        .await
        .unwrap();

    assert!(registry
        .lookup_by_alias(&ctx, alias)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn an_alias_holder_with_unknown_health_is_live_not_stale() {
    let registry = new_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let alias = "Counter:unknown:ns:t1";
    let mut holder = create_test_registration("holder", ObjectType::ObjectTypeActor);
    holder.alias = alias.to_string();
    holder.health_status = HealthStatus::HealthStatusUnknown as i32;
    registry.register(&ctx, holder).await.unwrap();

    let mut newcomer = create_test_registration("newcomer", ObjectType::ObjectTypeActor);
    newcomer.alias = alias.to_string();
    let result = registry
        .register_with_unique_alias(&ctx, newcomer, true)
        .await
        .unwrap();

    assert!(matches!(result, RegisterResult::AlreadyExists { .. }));
    assert!(
        registry
            .lookup(&ctx, ObjectType::ObjectTypeActor, "holder")
            .await
            .unwrap()
            .is_some(),
        "the holder was not deleted as stale"
    );
}

mod cache {
    use super::*;
    use crate::object_registry::alias::{AliasKey, AliasLruCache};
    use std::time::Duration;

    fn entry(id: &str) -> Option<ObjectRegistration> {
        Some(create_test_registration(id, ObjectType::ObjectTypeActor))
    }

    fn key(alias: &str) -> AliasKey {
        ("t1".to_string(), "ns".to_string(), alias.to_string())
    }

    #[test]
    fn a_fill_that_began_before_an_eviction_is_not_cached() {
        let mut cache = AliasLruCache::new(4, Duration::from_secs(60));
        let epoch = cache.epoch();
        cache.remove(&key("a"));

        cache.insert_if_unchanged(key("a"), entry("stale"), epoch);

        assert!(
            cache.get(&key("a")).is_none(),
            "the stale read must not overwrite the eviction"
        );
    }

    #[test]
    fn a_fill_with_no_eviction_since_is_cached() {
        let mut cache = AliasLruCache::new(4, Duration::from_secs(60));
        let epoch = cache.epoch();

        cache.insert_if_unchanged(key("a"), entry("fresh"), epoch);

        assert!(cache.get(&key("a")).is_some());
    }

    #[test]
    fn evicts_the_oldest_entry_at_capacity() {
        let mut cache = AliasLruCache::new(2, Duration::from_secs(60));
        cache.insert(key("a"), entry("a"));
        cache.insert(key("b"), entry("b"));
        cache.insert(key("c"), entry("c"));

        assert!(cache.get(&key("a")).is_none());
        assert!(cache.get(&key("b")).is_some());
        assert!(cache.get(&key("c")).is_some());
    }

    #[test]
    fn reinserting_a_key_does_not_evict() {
        let mut cache = AliasLruCache::new(2, Duration::from_secs(60));
        cache.insert(key("a"), entry("a"));
        cache.insert(key("b"), entry("b"));
        cache.insert(key("a"), None);

        assert_eq!(cache.get(&key("a")), Some(None));
        assert!(cache.get(&key("b")).is_some());
    }

    #[test]
    fn a_reinserted_key_is_evicted_by_its_latest_insertion() {
        let mut cache = AliasLruCache::new(2, Duration::from_secs(60));
        cache.insert(key("a"), entry("a"));
        cache.insert(key("b"), entry("b"));
        cache.insert(key("a"), entry("a"));
        cache.insert(key("c"), entry("c"));

        // "b" is now the oldest insertion; the stale first marker of "a" must not evict it.
        assert!(cache.get(&key("b")).is_none());
        assert!(cache.get(&key("a")).is_some());
        assert!(cache.get(&key("c")).is_some());
    }

    #[test]
    fn remove_forgets_the_key() {
        let mut cache = AliasLruCache::new(2, Duration::from_secs(60));
        cache.insert(key("a"), entry("a"));
        cache.remove(&key("a"));
        cache.remove(&key("never-inserted"));

        assert!(cache.get(&key("a")).is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn removals_do_not_let_the_eviction_queue_grow_without_bound() {
        let mut cache = AliasLruCache::new(4, Duration::from_secs(60));
        for round in 0..100 {
            let alias = format!("alias-{round}");
            cache.insert(key(&alias), entry(&alias));
            cache.remove(&key(&alias));
        }

        assert_eq!(cache.len(), 0);
        assert!(
            cache.queued() <= 4 * 2 + 1,
            "stale markers were trimmed: {}",
            cache.queued()
        );
    }

    #[test]
    fn refreshing_one_alias_does_not_let_the_eviction_queue_grow_without_bound() {
        let mut cache = AliasLruCache::new(4, Duration::from_secs(60));
        for _ in 0..10_000 {
            cache.insert(key("hot"), entry("hot"));
        }

        assert_eq!(cache.len(), 1);
        assert!(
            cache.queued() <= 4 * 2 + 1,
            "stale markers were trimmed: {}",
            cache.queued()
        );
    }

    #[test]
    fn keys_with_the_separator_character_do_not_collide() {
        let mut cache = AliasLruCache::new(4, Duration::from_secs(60));
        let first: AliasKey = ("a\u{1f}b".to_string(), "c".to_string(), "d".to_string());
        let second: AliasKey = ("a".to_string(), "b\u{1f}c".to_string(), "d".to_string());
        cache.insert(first.clone(), entry("first"));

        assert!(cache.get(&second).is_none());
        assert!(cache.get(&first).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn entries_expire_after_the_ttl() {
        let mut cache = AliasLruCache::new(2, Duration::from_secs(30));
        cache.insert(key("a"), entry("a"));

        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(cache.get(&key("a")).is_some());

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(cache.get(&key("a")).is_none());
    }
}
