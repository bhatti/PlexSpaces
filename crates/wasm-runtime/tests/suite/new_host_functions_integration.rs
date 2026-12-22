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

//! Integration tests for new WASM host functions (KeyValue, ProcessGroups, Locks, Registry)
//! Validates that all new abstractions are available via WASM and working correctly
//!
//! NOTE: These tests are designed to run offline without network access or SSL.
//! All tests use in-memory services (SqlKVStore on sqlite::memory:, MemoryLockManager, SqliteJournalStorage on :memory:)
//! and do not require external services or network connectivity.

#[cfg(feature = "component-model")]
mod tests {
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_actor::process_groups::ProcessGroupRegistry;
    use plexspaces_actor::{ActorId, RequestContext, RequestContextExt};
    use plexspaces_keyvalue::locks::sql::SqlLockManager;
    use plexspaces_keyvalue::sql::SqlKVStore;
    use plexspaces_wasm_runtime::component_host::plexspaces::actor::{
        keyvalue::Host as KeyValueHost, locks::Host as LocksHost,
        process_groups::Host as ProcessGroupsHost, registry::Host as RegistryHost, types::Context,
    };
    use plexspaces_wasm_runtime::component_host::{
        KeyValueImpl, LocksImpl, ProcessGroupsImpl, RegistryImpl,
    };
    use plexspaces_wasm_runtime::HostFunctions;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::RwLock;

    /// Simple in-memory KeyValueStore for testing (implements plexspaces_common::KeyValueStore)
    struct TestMemoryKVStore {
        data: RwLock<HashMap<String, Vec<u8>>>,
    }

    impl TestMemoryKVStore {
        fn new() -> Self {
            Self {
                data: RwLock::new(HashMap::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl plexspaces_common::KeyValueStore for TestMemoryKVStore {
        async fn get(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
        ) -> plexspaces_common::KeyValueStoreResult<Option<Vec<u8>>> {
            Ok(self.data.read().await.get(key).cloned())
        }

        async fn put(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
            value: Vec<u8>,
        ) -> plexspaces_common::KeyValueStoreResult<()> {
            self.data.write().await.insert(key.to_string(), value);
            Ok(())
        }

        async fn put_with_ttl(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
            value: Vec<u8>,
            _ttl: Duration,
        ) -> plexspaces_common::KeyValueStoreResult<()> {
            self.data.write().await.insert(key.to_string(), value);
            Ok(())
        }

        async fn delete(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
        ) -> plexspaces_common::KeyValueStoreResult<()> {
            self.data.write().await.remove(key);
            Ok(())
        }

        async fn exists(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
        ) -> plexspaces_common::KeyValueStoreResult<bool> {
            Ok(self.data.read().await.contains_key(key))
        }

        async fn list_keys(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            prefix: &str,
        ) -> plexspaces_common::KeyValueStoreResult<Vec<String>> {
            Ok(self
                .data
                .read()
                .await
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }

        async fn cas(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
            expected: Option<Vec<u8>>,
            new_value: Vec<u8>,
        ) -> plexspaces_common::KeyValueStoreResult<bool> {
            let mut data = self.data.write().await;
            let current = data.get(key).cloned();
            if current == expected {
                data.insert(key.to_string(), new_value);
                Ok(true)
            } else {
                Ok(false)
            }
        }

        async fn increment(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            key: &str,
            delta: i64,
        ) -> plexspaces_common::KeyValueStoreResult<i64> {
            let mut data = self.data.write().await;
            let current = data
                .get(key)
                .and_then(|v| String::from_utf8(v.clone()).ok())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let new_val = current + delta;
            data.insert(key.to_string(), new_val.to_string().into_bytes());
            Ok(new_val)
        }

        async fn get_ttl(
            &self,
            _ctx: &plexspaces_actor::RequestContext,
            _key: &str,
        ) -> plexspaces_common::KeyValueStoreResult<Option<std::time::Duration>> {
            Ok(None)
        }

        async fn multi_get(
            &self,
            ctx: &plexspaces_actor::RequestContext,
            keys: &[&str],
        ) -> plexspaces_common::KeyValueStoreResult<Vec<Option<Vec<u8>>>> {
            let mut results = Vec::with_capacity(keys.len());
            for k in keys {
                results.push(self.get(ctx, k).await?);
            }
            Ok(results)
        }

        async fn multi_put(
            &self,
            ctx: &plexspaces_actor::RequestContext,
            pairs: &[(&str, Vec<u8>)],
        ) -> plexspaces_common::KeyValueStoreResult<()> {
            for (k, v) in pairs {
                self.put(ctx, k, v.clone()).await?;
            }
            Ok(())
        }
    }

    // Helper to create context for tests
    fn test_context(tenant_id: &str, namespace: &str) -> Context {
        Context {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            headers: vec![],
        }
    }

    async fn create_test_host_functions_with_services() -> Arc<HostFunctions> {
        // Create in-memory services for testing (using SQLite :memory: backends)
        // SqlKVStore implements plexspaces_common::KeyValueStore (for ProcessGroupRegistry)
        // TestMemoryKVStore implements plexspaces_common::KeyValueStore (for HostFunctions)
        let kv_store_for_pg: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
        let kv_store_for_host: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(TestMemoryKVStore::new());
        let process_group_registry = Arc::new(ProcessGroupRegistry::new(
            "test-node".to_string(),
            kv_store_for_pg,
        ));
        let lock_manager = Arc::new(SqlLockManager::new_sqlite("sqlite::memory:").await.unwrap());
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));

        // Create default in-memory journal storage for testing
        use plexspaces_journaling::{JournalStorage, SqliteJournalStorage};
        let journal_storage: Arc<dyn JournalStorage + Send + Sync> =
            Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());

        Arc::new(
            HostFunctions::with_all_services(
                None, // No message sender
                None, // No channel service
                Some(kv_store_for_host),
                Some(process_group_registry),
                Some(lock_manager),
                Some(object_registry),
                Some(journal_storage),
                None, // No blob service
                None, // No elastic pool service
                None, // No outbound HTTP client
                None, // No shared timer pool
            )
            .with_tenant("test-tenant".to_string(), "test".to_string())
            .with_node_id("test-node".to_string())
            .with_node_grpc_address("http://test-node:8000".to_string()),
        )
    }

    async fn create_test_host_functions_with_tenant(
        tenant_id: &str,
        namespace: &str,
    ) -> Arc<HostFunctions> {
        let kv_store_for_pg: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
        let kv_store_for_host: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(TestMemoryKVStore::new());
        let process_group_registry = Arc::new(ProcessGroupRegistry::new(
            "test-node".to_string(),
            kv_store_for_pg,
        ));
        let lock_manager = Arc::new(SqlLockManager::new_sqlite("sqlite::memory:").await.unwrap());
        let object_repo = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        let object_registry = Arc::new(ObjectRegistryImpl::new(object_repo));

        use plexspaces_journaling::{JournalStorage, SqliteJournalStorage};
        let journal_storage: Arc<dyn JournalStorage + Send + Sync> =
            Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());

        Arc::new(
            HostFunctions::with_all_services(
                None,
                None,
                Some(kv_store_for_host),
                Some(process_group_registry),
                Some(lock_manager),
                Some(object_registry),
                Some(journal_storage),
                None,
                None,
                None,
                None,
            )
            .with_tenant(tenant_id.to_string(), namespace.to_string())
            .with_node_id("test-node".to_string())
            .with_node_grpc_address("http://test-node:8000".to_string()),
        )
    }

    #[tokio::test]
    async fn test_keyvalue_impl_get_put() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut kv = KeyValueImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Put a value
        let result = kv
            .put(
                test_context("", ""),
                "test-key".to_string(),
                b"test-value".to_vec(),
            )
            .await;
        assert!(result.is_ok(), "put should succeed");

        // ACT: Get the value
        let result = kv.get(test_context("", ""), "test-key".to_string()).await;
        assert!(result.is_ok(), "get should succeed");
        let value = result.unwrap();
        assert_eq!(value, Some(b"test-value".to_vec()));
    }

    #[tokio::test]
    async fn test_keyvalue_impl_delete_exists() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut kv = KeyValueImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Put a value
        kv.put(
            test_context("", ""),
            "test-key".to_string(),
            b"test-value".to_vec(),
        )
        .await
        .unwrap();

        // ACT: Check exists
        let result = kv
            .exists(test_context("", ""), "test-key".to_string())
            .await;
        assert!(result.is_ok(), "exists should succeed");
        assert_eq!(result.unwrap(), true);

        // ACT: Delete the value
        let result = kv
            .delete(test_context("", ""), "test-key".to_string())
            .await;
        assert!(result.is_ok(), "delete should succeed");

        // ACT: Check exists again
        let result = kv
            .exists(test_context("", ""), "test-key".to_string())
            .await;
        assert!(result.is_ok(), "exists should succeed");
        assert_eq!(result.unwrap(), false);
    }

    #[tokio::test]
    async fn test_keyvalue_impl_increment() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut kv = KeyValueImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Increment (creates key with 0 if not exists)
        let result = kv
            .increment(test_context("", ""), "counter".to_string(), 5)
            .await;
        assert!(result.is_ok(), "increment should succeed");
        assert_eq!(result.unwrap(), 5);

        // ACT: Increment again
        let result = kv
            .increment(test_context("", ""), "counter".to_string(), 3)
            .await;
        assert!(result.is_ok(), "increment should succeed");
        assert_eq!(result.unwrap(), 8);
    }

    #[tokio::test]
    async fn test_keyvalue_impl_compare_and_swap() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut kv = KeyValueImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: CAS with None (key must not exist)
        let result = kv
            .compare_and_swap(
                test_context("", ""),
                "cas-key".to_string(),
                None,
                b"new-value".to_vec(),
            )
            .await;
        assert!(result.is_ok(), "CAS should succeed");
        assert_eq!(result.unwrap(), true);

        // ACT: CAS with Some (key must equal expected)
        let result = kv
            .compare_and_swap(
                test_context("", ""),
                "cas-key".to_string(),
                Some(b"new-value".to_vec()),
                b"updated-value".to_vec(),
            )
            .await;
        assert!(result.is_ok(), "CAS should succeed");
        assert_eq!(result.unwrap(), true);

        // ACT: CAS with wrong expected value (should fail)
        let result = kv
            .compare_and_swap(
                test_context("", ""),
                "cas-key".to_string(),
                Some(b"wrong-value".to_vec()),
                b"another-value".to_vec(),
            )
            .await;
        assert!(result.is_ok(), "CAS should succeed");
        assert_eq!(result.unwrap(), false);
    }

    #[tokio::test]
    async fn test_keyvalue_impl_without_service() {
        // ARRANGE: HostFunctions without KeyValueStore
        let host_functions = Arc::new(HostFunctions::new());
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let mut kv = KeyValueImpl {
            actor_id: actor_id.clone(),
            host_functions,
        };

        // ACT: Try to get (should fail with Internal error)
        let result = kv.get(test_context("", ""), "test-key".to_string()).await;
        let error = result.expect_err("get should fail when KeyValueStore not configured");
        // actor-error is now a string (JSON), not a record
        assert!(
            error.contains("not configured"),
            "Error should mention not configured, got: {}",
            error
        );
    }

    #[tokio::test]
    async fn test_process_groups_impl_create_join_leave() {
        // ARRANGE
        // The actor lives in the namespace of the host's deployed-code context, which only
        // reaches its own namespace.
        let actor_id = ActorId::new("test-actor", "wasm", "test", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut pg = ProcessGroupsImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Create group
        // The group is created in the "test" namespace of the guest's request context
        let result = pg
            .create_group(
                test_context("", "test"),
                "test-group".to_string(),
                "test".to_string(),
            )
            .await;
        assert!(result.is_ok(), "create_group should succeed");

        // ACT: Join group
        let result = pg
            .join_group(
                test_context("", "test"),
                "test-group".to_string(),
                "test".to_string(),
                vec!["topic1".to_string(), "topic2".to_string()],
            )
            .await;
        assert!(result.is_ok(), "join_group should succeed");

        // ACT: Get members
        // get_members runs in the host's request context, the scope the group was created in,
        // so the group is found
        let result = pg
            .get_members(test_context("", "test"), "test-group".to_string())
            .await;
        assert!(result.is_ok(), "get_members should succeed");
        let members = result.unwrap();
        // Convert ActorId to string for comparison
        let actor_id_str = actor_id.to_string();
        let member_strings: Vec<String> = members.iter().map(|id| id.to_string()).collect();
        assert!(
            member_strings.contains(&actor_id_str),
            "actor should be in group"
        );

        // ACT: Leave group
        let result = pg
            .leave_group(test_context("", "test"), "test-group".to_string())
            .await;
        assert!(result.is_ok(), "leave_group should succeed");
    }

    #[tokio::test]
    async fn a_guest_sees_the_fixed_group_message_not_the_error_detail() {
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut pg = ProcessGroupsImpl {
            actor_id,
            host_functions,
        };

        let error = pg
            .get_members(test_context("", "test"), "missing-group-xyz".to_string())
            .await
            .expect_err("a missing group is an error");

        assert_eq!(
            error,
            r#"{"code":"actor-not-found","message":"group not found"}"#
        );
    }

    #[tokio::test]
    async fn test_process_groups_impl_publish_to_group() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "test", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut pg = ProcessGroupsImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Create group and join
        // Use "test" namespace which is in the search list for internal context
        pg.create_group(
            test_context("", "test"),
            "test-group".to_string(),
            "test".to_string(),
        )
        .await
        .unwrap();
        pg.join_group(
            test_context("", "test"),
            "test-group".to_string(),
            "test".to_string(),
            vec![],
        )
        .await
        .unwrap();

        // ACT: Publish to group
        let result = pg
            .publish_to_group(
                test_context("", "test"),
                "test-group".to_string(),
                Some("topic1".to_string()),
                b"test-message".to_vec(),
            )
            .await;
        assert!(result.is_ok(), "publish_to_group should succeed");
        let recipients = result.unwrap();
        // Convert ActorId to string for comparison
        let actor_id_str = actor_id.to_string();
        let recipient_strings: Vec<String> = recipients.iter().map(|id| id.to_string()).collect();
        // Actor should receive message since it joined with empty topics list (receives all)
        assert!(
            recipient_strings.contains(&actor_id_str),
            "actor should receive message"
        );
    }

    #[tokio::test]
    async fn test_locks_impl_acquire_release() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut locks = LocksImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Acquire lock
        let result = locks
            .acquire(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-1".to_string(),
                30000, // 30 seconds
            )
            .await;
        assert!(result.is_ok(), "acquire should succeed");
        let lock = result.unwrap();
        assert_eq!(lock.lock_key, "test-lock");
        assert_eq!(lock.holder_id, "holder-1");
        assert!(lock.locked);

        // ACT: Release lock
        let result = locks
            .release(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-1".to_string(),
                lock.version,
                false, // Don't delete
            )
            .await;
        assert!(result.is_ok(), "release should succeed");
    }

    #[tokio::test]
    async fn test_locks_impl_renew() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut locks = LocksImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Acquire lock
        let lock = locks
            .acquire(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-1".to_string(),
                30000,
            )
            .await
            .unwrap();

        // ACT: Renew lock
        let result = locks
            .renew(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-1".to_string(),
                lock.version.clone(),
                60000, // 60 seconds
            )
            .await;
        assert!(result.is_ok(), "renew should succeed");
        let renewed = result.unwrap();
        assert_ne!(
            renewed.version, lock.version,
            "version should change after renew"
        );
    }

    #[tokio::test]
    async fn test_locks_impl_try_acquire() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut locks = LocksImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        // ACT: Try acquire (should succeed)
        let result = locks
            .try_acquire(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-1".to_string(),
                30000,
            )
            .await;
        assert!(result.is_ok(), "try_acquire should succeed");
        assert!(result.unwrap().is_some(), "lock should be acquired");

        // ACT: Try acquire again (should return None - lock already held)
        let result = locks
            .try_acquire(
                test_context("", ""),
                "test-lock".to_string(),
                "holder-2".to_string(),
                30000,
            )
            .await;
        assert!(result.is_ok(), "try_acquire should succeed");
        assert!(
            result.unwrap().is_none(),
            "lock should not be acquired (already held)"
        );
    }

    /// Actors deployed for `tenant-a` and `tenant-b` on the same stores, as on one node.
    struct TwoTenants {
        host_a: Arc<HostFunctions>,
        host_b: Arc<HostFunctions>,
        kv: Arc<dyn plexspaces_common::KeyValueStore>,
    }

    async fn two_tenants() -> TwoTenants {
        let kv: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
        let pg_kv: Arc<dyn plexspaces_common::KeyValueStore> =
            Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
        let registry = Arc::new(ProcessGroupRegistry::new("test-node".to_string(), pg_kv));
        let locks = Arc::new(SqlLockManager::new_sqlite("sqlite::memory:").await.unwrap());
        let host = |tenant: &str| {
            Arc::new(
                HostFunctions::with_all_services(
                    None,
                    None,
                    Some(kv.clone()),
                    Some(registry.clone()),
                    Some(locks.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .with_tenant(tenant.to_string(), "ns".to_string())
                .with_node_id("test-node".to_string())
                .with_node_grpc_address("http://test-node:8000".to_string()),
            )
        };
        TwoTenants {
            host_a: host("tenant-a"),
            host_b: host("tenant-b"),
            kv,
        }
    }

    fn actor_id() -> ActorId {
        ActorId::new("test-actor", "wasm", "ns", "test-node").unwrap()
    }

    /// A guest that names another tenant in its context still reads and writes its own
    /// deploy-time tenant's keys.
    #[tokio::test]
    async fn keyvalue_ignores_the_tenant_a_guest_claims() {
        let t = two_tenants().await;
        let mut a = KeyValueImpl {
            actor_id: actor_id(),
            host_functions: t.host_a.clone(),
        };
        let mut b = KeyValueImpl {
            actor_id: actor_id(),
            host_functions: t.host_b.clone(),
        };

        a.put(
            test_context("tenant-b", "ns"),
            "k".to_string(),
            b"a-secret".to_vec(),
        )
        .await
        .unwrap();

        assert_eq!(
            b.get(test_context("tenant-a", "ns"), "k".to_string())
                .await
                .unwrap(),
            None,
            "tenant-b must not read tenant-a's key by claiming tenant-a"
        );
        assert_eq!(
            a.get(test_context("tenant-b", "ns"), "k".to_string())
                .await
                .unwrap(),
            Some(b"a-secret".to_vec())
        );
        let owner = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
        assert_eq!(
            t.kv.get(&owner, "k").await.unwrap(),
            Some(b"a-secret".to_vec())
        );
        let other = RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string());
        assert_eq!(t.kv.get(&other, "k").await.unwrap(), None);
    }

    /// A lock held by tenant-a is not visible to tenant-b, whatever tenant the guest claims.
    #[tokio::test]
    async fn locks_ignore_the_tenant_a_guest_claims() {
        let t = two_tenants().await;
        let mut a = LocksImpl {
            actor_id: actor_id(),
            host_functions: t.host_a.clone(),
        };
        let mut b = LocksImpl {
            actor_id: actor_id(),
            host_functions: t.host_b.clone(),
        };

        let held = a
            .try_acquire(
                test_context("tenant-b", "ns"),
                "L".to_string(),
                "a".to_string(),
                30_000,
            )
            .await
            .unwrap();
        assert!(held.is_some());

        let other = b
            .try_acquire(
                test_context("tenant-a", "ns"),
                "L".to_string(),
                "b".to_string(),
                30_000,
            )
            .await
            .unwrap();
        assert!(
            other.is_some(),
            "tenant-b's lock is independent of tenant-a's"
        );
        let again = a
            .try_acquire(
                test_context("tenant-a", "ns"),
                "L".to_string(),
                "a2".to_string(),
                30_000,
            )
            .await
            .unwrap();
        assert!(again.is_none(), "tenant-a's own lock is still held");
    }

    /// A process group of tenant-a is invisible to tenant-b, whatever tenant the guest claims.
    #[tokio::test]
    async fn process_groups_ignore_the_tenant_a_guest_claims() {
        let t = two_tenants().await;
        let mut a = ProcessGroupsImpl {
            actor_id: actor_id(),
            host_functions: t.host_a.clone(),
        };
        let mut b = ProcessGroupsImpl {
            actor_id: actor_id(),
            host_functions: t.host_b.clone(),
        };

        a.create_group(
            test_context("tenant-b", "ns"),
            "g".to_string(),
            "ns".to_string(),
        )
        .await
        .unwrap();

        let seen_by_b = b.list_groups(test_context("tenant-a", "ns")).await.unwrap();
        assert!(
            seen_by_b.is_empty(),
            "tenant-b listed tenant-a's groups: {seen_by_b:?}"
        );
        let seen_by_a = a.list_groups(test_context("tenant-b", "ns")).await.unwrap();
        assert_eq!(seen_by_a, vec!["g".to_string()]);
    }

    /// Leader election: 2 actors, same lock (tenant/namespace/key), 2 different holder_ids.
    /// Must enforce single holder: first acquires, second fails until first releases.
    /// Uses same (tenant, namespace, lock_key) as simple_component_host for lock_id "leader".
    #[tokio::test]
    async fn test_leader_election_two_actors_same_lock() {
        let lock_manager = Arc::new(SqlLockManager::new_sqlite("sqlite::memory:").await.unwrap());
        let host_functions = Arc::new(
            HostFunctions::with_all_services(
                None,
                None,
                Some(Arc::new(TestMemoryKVStore::new())),
                Some(Arc::new(ProcessGroupRegistry::new(
                    "test-node".to_string(),
                    {
                        let kv: Arc<dyn plexspaces_common::KeyValueStore> =
                            Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
                        kv
                    },
                ))),
                Some(lock_manager),
                Some(Arc::new(ObjectRegistryImpl::new(Arc::new(
                    SqliteObjectRegistryRepository::new(
                        ":memory:",
                        Arc::new(plexspaces_common::SystemClock),
                    )
                    .await
                    .unwrap(),
                )))),
                Some(Arc::new(
                    plexspaces_journaling::SqliteJournalStorage::new(":memory:")
                        .await
                        .unwrap(),
                )),
                None, // blob_service
                None, // elastic_pool_service
                None, // outbound_http_client
                None, // shared_timer_pool
            )
            .with_tenant("test-tenant".to_string(), "leader-election".to_string()),
        );
        let ctx_leader = test_context("test-tenant", "leader-election");
        let lock_key = "leader".to_string();
        let holder_term1 = "LeaderElection:leader-election-term1@test-node".to_string();
        let holder_term2 = "LeaderElection:leader-election-term2@test-node".to_string();

        let mut locks1 = LocksImpl {
            actor_id: ActorId::new(
                "leader-election-term1",
                "LeaderElection",
                "default",
                "test-node",
            )
            .unwrap(),
            host_functions: host_functions.clone(),
        };
        let mut locks2 = LocksImpl {
            actor_id: ActorId::new(
                "leader-election-term2",
                "LeaderElection",
                "default",
                "test-node",
            )
            .unwrap(),
            host_functions: host_functions.clone(),
        };

        let lease_ms = 30_000u64;

        // Term1 try_acquire -> must succeed
        let r1 = locks1
            .try_acquire(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term1.clone(),
                lease_ms,
            )
            .await
            .unwrap();
        let lock1 = r1.expect("term1 must acquire leader lock");
        assert!(lock1.locked);
        assert_eq!(lock1.holder_id, holder_term1);

        // Term2 try_acquire -> must fail (same lock, different holder)
        let r2 = locks2
            .try_acquire(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term2.clone(),
                lease_ms,
            )
            .await
            .unwrap();
        assert!(
            r2.is_none(),
            "term2 must NOT acquire while term1 holds lock"
        );

        // Term1 renew -> success
        let renewed = locks1
            .renew(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term1.clone(),
                lock1.version,
                lease_ms,
            )
            .await
            .unwrap();
        assert!(!renewed.version.is_empty());

        // Term2 try_acquire again -> still none
        let r2b = locks2
            .try_acquire(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term2.clone(),
                lease_ms,
            )
            .await
            .unwrap();
        assert!(r2b.is_none());

        // Term1 release
        locks1
            .release(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term1.clone(),
                renewed.version,
                false,
            )
            .await
            .unwrap();

        // Term2 can now acquire
        let r2c = locks2
            .try_acquire(
                ctx_leader.clone(),
                lock_key.clone(),
                holder_term2.clone(),
                lease_ms,
            )
            .await
            .unwrap();
        let lock2 = r2c.expect("term2 must acquire after term1 release");
        assert!(lock2.locked);
        assert_eq!(lock2.holder_id, holder_term2);
    }

    fn encode_register_request(
        object_id: &str,
        object_type: i32,
        grpc_address: &str,
        object_category: &str,
        capabilities: Vec<String>,
        labels: Vec<String>,
    ) -> Vec<u8> {
        use prost::Message;
        let registration = plexspaces_proto::object_registry::v1::ObjectRegistration {
            object_id: object_id.to_string(),
            object_type,
            grpc_address: grpc_address.to_string(),
            object_category: object_category.to_string(),
            capabilities,
            labels,
            health_status: plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusHealthy
                as i32,
            ..Default::default()
        };
        plexspaces_proto::object_registry::v1::RegisterRequest {
            registration: Some(registration),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn encode_lookup_request(object_id: &str, object_type: i32) -> Vec<u8> {
        use prost::Message;
        plexspaces_proto::object_registry::v1::LookupRequest {
            object_id: object_id.to_string(),
            object_type,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn encode_unregister_request(object_id: &str, object_type: i32) -> Vec<u8> {
        use prost::Message;
        plexspaces_proto::object_registry::v1::UnregisterRequest {
            object_id: object_id.to_string(),
            object_type,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn encode_discover_request(object_type: i32, tenant_id: &str, namespace: &str) -> Vec<u8> {
        use prost::Message;
        plexspaces_proto::object_registry::v1::DiscoverRequest {
            object_type,
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            page_size: 100,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn encode_heartbeat_request(object_id: &str, object_type: i32) -> Vec<u8> {
        use prost::Message;
        plexspaces_proto::object_registry::v1::HeartbeatRequest {
            object_id: object_id.to_string(),
            object_type,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn decode_lookup_response(
        bytes: Vec<u8>,
    ) -> Option<plexspaces_proto::object_registry::v1::ObjectRegistration> {
        use prost::Message;
        if bytes.is_empty() {
            return None;
        }
        plexspaces_proto::object_registry::v1::LookupResponse::decode(bytes.as_slice())
            .ok()
            .and_then(|r| r.registration)
    }

    fn decode_discover_response(
        bytes: Vec<u8>,
    ) -> Vec<plexspaces_proto::object_registry::v1::ObjectRegistration> {
        use prost::Message;
        if bytes.is_empty() {
            return vec![];
        }
        plexspaces_proto::object_registry::v1::DiscoverResponse::decode(bytes.as_slice())
            .map(|r| r.registrations)
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn test_registry_impl_register_lookup() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;

        // ACT: Register object
        let result = registry
            .register(encode_register_request(
                "test-object",
                actor_type,
                "http://test:8000",
                "GenServer",
                vec!["persistent".to_string()],
                vec!["env=test".to_string()],
            ))
            .await;
        assert!(result.is_ok(), "register should succeed");

        // ACT: Lookup object
        let result = registry
            .lookup(encode_lookup_request("test-object", actor_type))
            .await;
        assert!(result.is_ok(), "lookup should succeed");
        let reg = decode_lookup_response(result.unwrap());
        assert!(reg.is_some(), "object should be found");
        let reg = reg.unwrap();
        assert_eq!(reg.object_id, "test-object");
        // The node stamps its own address on a tenant row (docs/security.md, "Application registrations").
        assert_eq!(reg.grpc_address, "http://test-node:8000");
    }

    #[tokio::test]
    async fn test_registry_impl_unregister() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;

        // ACT: Register then unregister
        registry
            .register(encode_register_request(
                "test-object",
                actor_type,
                "http://test:8000",
                "",
                vec![],
                vec![],
            ))
            .await
            .unwrap();

        let result = registry
            .unregister(encode_unregister_request("test-object", actor_type))
            .await;
        assert!(result.is_ok(), "unregister should succeed");

        // ACT: Lookup should return None
        let result = registry
            .lookup(encode_lookup_request("test-object", actor_type))
            .await;
        assert!(result.is_ok(), "lookup should succeed");
        assert!(
            decode_lookup_response(result.unwrap()).is_none(),
            "object should not be found after unregister"
        );
    }

    #[tokio::test]
    async fn a_guest_registration_cannot_carry_the_canonical_id_of_a_foreign_namespace() {
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut registry = RegistryImpl {
            actor_id,
            host_functions,
        };
        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;
        let register = |object_id: &str| {
            encode_register_request(
                object_id,
                actor_type,
                "http://test:8000",
                "",
                vec![],
                vec![],
            )
        };

        // A canonical id names its namespace; a plain id names none.
        let own = ActorId::new("worker", "wasm", "test", "test-node")
            .unwrap()
            .to_string();
        let foreign = ActorId::new("worker", "wasm", "other", "test-node")
            .unwrap()
            .to_string();
        registry.register(register(&own)).await.unwrap();
        registry.register(register("plain-id")).await.unwrap();
        let denied = registry.register(register(&foreign)).await.unwrap_err();
        assert!(
            denied.contains(plexspaces_common::NAMESPACE_NOT_ALLOWED_MESSAGE),
            "{denied:?}"
        );
    }

    #[tokio::test]
    async fn a_guest_application_row_must_name_this_node() {
        use plexspaces_proto::object_registry::v1::{
            ObjectRegistration, ObjectType, RegisterRequest,
        };
        use prost::Message;
        let store = new_store().await;
        let host_functions = HostFunctions::with_all_services(
            None,
            None,
            None,
            None,
            None,
            Some(store.clone()),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tenant("t1".to_string(), "ns".to_string())
        .with_node_id("test-node".to_string())
        .with_node_grpc_address("http://test-node:8000".to_string());
        let mut registry = RegistryImpl {
            actor_id: ActorId::new("pager", "wasm", "ns", "test-node").unwrap(),
            host_functions: Arc::new(host_functions),
        };
        let application = |node_id: &str, address: &str| {
            RegisterRequest {
                registration: Some(ObjectRegistration {
                    object_id: format!("app@{node_id}"),
                    object_type: ObjectType::ObjectTypeApplication as i32,
                    node_id: node_id.to_string(),
                    grpc_address: address.to_string(),
                    tenant_id: "t1".to_string(),
                    namespace: "ns".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_to_vec()
        };

        registry
            .register(application("test-node", "http://test-node:8000"))
            .await
            .unwrap();
        registry
            .register(application("test-node", ""))
            .await
            .unwrap();
        registry.register(application("", "")).await.unwrap();
        for (node_id, address) in [
            ("other-node", "http://test-node:8000"),
            ("test-node", "http://evil:9"),
        ] {
            let refused = registry
                .register(application(node_id, address))
                .await
                .unwrap_err();
            assert!(
                refused.contains("name this node"),
                "{node_id} {address}: {refused}"
            );
        }
    }

    #[tokio::test]
    async fn test_registry_impl_discover() {
        // ARRANGE — host_functions with tenant "default" so RequestContext.tenant_id matches
        // the tenant_id in the registered objects.
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_tenant("default", "default").await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;

        // ACT: Register multiple objects (use non-empty tenant/namespace for proper key generation)
        registry
            .register({
                use prost::Message;
                let reg = plexspaces_proto::object_registry::v1::ObjectRegistration {
                    object_id: "actor1".to_string(),
                    object_type: actor_type,
                    grpc_address: "http://test:8000".to_string(),
                    tenant_id: "default".to_string(),
                    namespace: "default".to_string(),
                    ..Default::default()
                };
                plexspaces_proto::object_registry::v1::RegisterRequest {
                    registration: Some(reg),
                    ..Default::default()
                }
                .encode_to_vec()
            })
            .await
            .unwrap();

        registry
            .register({
                use prost::Message;
                let reg = plexspaces_proto::object_registry::v1::ObjectRegistration {
                    object_id: "actor2".to_string(),
                    object_type: actor_type,
                    grpc_address: "http://test:8001".to_string(),
                    tenant_id: "default".to_string(),
                    namespace: "default".to_string(),
                    ..Default::default()
                };
                plexspaces_proto::object_registry::v1::RegisterRequest {
                    registration: Some(reg),
                    ..Default::default()
                }
                .encode_to_vec()
            })
            .await
            .unwrap();

        // ACT: Discover all actors (use same context as registration)
        let result = registry
            .discover(encode_discover_request(actor_type, "default", "default"))
            .await;
        assert!(result.is_ok(), "discover should succeed");
        let objects = decode_discover_response(result.unwrap());
        assert!(
            objects.len() >= 2,
            "should find at least 2 actors, found {}",
            objects.len()
        );
    }

    /// A guest-side registry for `tenant`/`namespace` over the shared in-memory `store`.
    async fn guest_registry(
        store: &Arc<ObjectRegistryImpl>,
        tenant: &str,
        namespace: &str,
    ) -> RegistryImpl {
        let host_functions = HostFunctions::with_all_services(
            None,
            None,
            None,
            None,
            None,
            Some(store.clone()),
            None,
            None,
            None,
            None,
            None,
        )
        .with_tenant(tenant.to_string(), namespace.to_string())
        .with_node_id("test-node".to_string())
        .with_node_grpc_address("http://test-node:8000".to_string());
        RegistryImpl {
            actor_id: ActorId::new("pager", "wasm", namespace, "test-node").unwrap(),
            host_functions: Arc::new(host_functions),
        }
    }

    async fn seed(
        registry: &mut RegistryImpl,
        tenant: &str,
        namespace: &str,
        id: &str,
        health: i32,
    ) {
        use prost::Message;
        let reg = plexspaces_proto::object_registry::v1::ObjectRegistration {
            object_id: id.to_string(),
            object_type: plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32,
            grpc_address: "http://test:8000".to_string(),
            tenant_id: tenant.to_string(),
            namespace: namespace.to_string(),
            health_status: health,
            ..Default::default()
        };
        registry
            .register(
                plexspaces_proto::object_registry::v1::RegisterRequest {
                    registration: Some(reg),
                    ..Default::default()
                }
                .encode_to_vec(),
            )
            .await
            .unwrap();
    }

    async fn discover_page(
        registry: &mut RegistryImpl,
        request: plexspaces_proto::object_registry::v1::DiscoverRequest,
    ) -> Result<plexspaces_proto::object_registry::v1::DiscoverResponse, String> {
        use prost::Message;
        let bytes = registry.discover(request.encode_to_vec()).await?;
        Ok(
            plexspaces_proto::object_registry::v1::DiscoverResponse::decode(bytes.as_slice())
                .unwrap(),
        )
    }

    async fn new_store() -> Arc<ObjectRegistryImpl> {
        Arc::new(ObjectRegistryImpl::new(Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        )))
    }

    #[tokio::test]
    async fn test_registry_impl_discover_pages_with_token_and_has_more() {
        use plexspaces_proto::object_registry::v1::{DiscoverRequest, HealthStatus};
        let store = new_store().await;
        let mut registry = guest_registry(&store, "t1", "ns").await;
        let healthy = HealthStatus::HealthStatusHealthy as i32;
        for id in ["a", "b", "c", "d", "e"] {
            seed(&mut registry, "t1", "ns", id, healthy).await;
        }

        let mut seen = Vec::new();
        let mut token = String::new();
        let mut pages = 0;
        loop {
            let page = discover_page(
                &mut registry,
                DiscoverRequest {
                    namespace: "ns".into(),
                    page_size: 2,
                    page_token: token.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            pages += 1;
            assert!(page.registrations.len() <= 2);
            assert_eq!(page.total_count, page.registrations.len() as i64);
            assert_eq!(page.has_more, !page.next_page_token.is_empty());
            seen.extend(page.registrations.iter().map(|r| r.object_id.clone()));
            if !page.has_more {
                break;
            }
            token = page.next_page_token;
        }
        assert_eq!(pages, 3);
        assert_eq!(seen, ["a", "b", "c", "d", "e"]);
    }

    #[tokio::test]
    async fn test_registry_impl_discover_exact_page_has_no_more() {
        use plexspaces_proto::object_registry::v1::DiscoverRequest;
        let store = new_store().await;
        let mut registry = guest_registry(&store, "t1", "ns").await;
        for id in ["a", "b"] {
            seed(&mut registry, "t1", "ns", id, 0).await;
        }
        let page = discover_page(
            &mut registry,
            DiscoverRequest {
                namespace: "ns".into(),
                page_size: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(page.registrations.len(), 2);
        assert!(!page.has_more);
        assert!(page.next_page_token.is_empty());
    }

    #[tokio::test]
    async fn test_registry_impl_discover_filters_by_health_set() {
        use plexspaces_proto::object_registry::v1::{DiscoverRequest, HealthStatus};
        let store = new_store().await;
        let mut registry = guest_registry(&store, "t1", "ns").await;
        let healthy = HealthStatus::HealthStatusHealthy as i32;
        let degraded = HealthStatus::HealthStatusDegraded as i32;
        let dead = HealthStatus::HealthStatusDead as i32;
        seed(&mut registry, "t1", "ns", "h", healthy).await;
        seed(&mut registry, "t1", "ns", "g", degraded).await;
        seed(&mut registry, "t1", "ns", "u", dead).await;

        let ids = |page: plexspaces_proto::object_registry::v1::DiscoverResponse| {
            let mut ids: Vec<_> = page
                .registrations
                .into_iter()
                .map(|r| r.object_id)
                .collect();
            ids.sort();
            ids
        };
        let single = discover_page(
            &mut registry,
            DiscoverRequest {
                namespace: "ns".into(),
                health_status: healthy,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(ids(single), ["h"]);

        let union = discover_page(
            &mut registry,
            DiscoverRequest {
                namespace: "ns".into(),
                health_status: healthy,
                health_statuses: vec![degraded],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(ids(union), ["g", "h"]);
    }

    #[tokio::test]
    async fn test_registry_impl_discover_rejects_foreign_and_malformed_tokens() {
        use plexspaces_actor::DiscoverCursor;
        use plexspaces_proto::object_registry::v1::DiscoverRequest;
        let store = new_store().await;
        let mut t1 = guest_registry(&store, "t1", "ns").await;
        let mut t2 = guest_registry(&store, "t2", "ns").await;
        for id in ["a", "b", "c"] {
            seed(&mut t1, "t1", "ns", id, 0).await;
            seed(&mut t2, "t2", "ns", id, 0).await;
        }
        let first = discover_page(
            &mut t1,
            DiscoverRequest {
                namespace: "ns".into(),
                page_size: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // A token minted for tenant t1 is refused for tenant t2.
        let foreign = discover_page(
            &mut t2,
            DiscoverRequest {
                namespace: "ns".into(),
                page_size: 1,
                page_token: first.next_page_token.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(foreign.contains("invalid-input"), "{foreign}");

        // So is a token for another namespace of the same tenant.
        let other_ns =
            DiscoverCursor::after(&plexspaces_proto::object_registry::v1::ObjectRegistration {
                tenant_id: "t1".into(),
                namespace: "other".into(),
                object_type: 1,
                object_id: "a".into(),
                ..Default::default()
            })
            .to_token();
        let wrong_ns = discover_page(
            &mut t1,
            DiscoverRequest {
                namespace: "ns".into(),
                page_token: other_ns,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(wrong_ns.contains("invalid-input"), "{wrong_ns}");

        for token in ["garbage", "v1.zz"] {
            let err = discover_page(
                &mut t1,
                DiscoverRequest {
                    namespace: "ns".into(),
                    page_token: token.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(err.contains("invalid-input"), "{err}");
        }
        let sorted = discover_page(
            &mut t1,
            DiscoverRequest {
                namespace: "ns".into(),
                sort_by: "name".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(sorted.contains("invalid-input"), "{sorted}");
    }

    #[tokio::test]
    async fn test_registry_impl_discover_paging_is_tenant_isolated() {
        use plexspaces_proto::object_registry::v1::DiscoverRequest;
        let store = new_store().await;
        let mut t1 = guest_registry(&store, "t1", "ns").await;
        let mut t2 = guest_registry(&store, "t2", "ns").await;
        for id in ["a", "b", "c"] {
            seed(&mut t1, "t1", "ns", id, 0).await;
        }
        seed(&mut t2, "t2", "ns", "only", 0).await;
        let page = discover_page(
            &mut t2,
            DiscoverRequest {
                namespace: "ns".into(),
                page_size: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(page.registrations.len(), 1);
        assert_eq!(page.registrations[0].object_id, "only");
        assert!(!page.has_more);
    }

    #[tokio::test]
    async fn test_registry_impl_heartbeat() {
        // ARRANGE
        let actor_id = ActorId::new("test-actor", "wasm", "default", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_services().await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;

        // ACT: Register object
        registry
            .register(encode_register_request(
                "test-object",
                actor_type,
                "http://test:8000",
                "",
                vec![],
                vec![],
            ))
            .await
            .unwrap();

        // ACT: Send heartbeat
        let result = registry
            .heartbeat(encode_heartbeat_request("test-object", actor_type))
            .await;
        assert!(result.is_ok(), "heartbeat should succeed");
    }

    /// Register an object with an alias for lookup-by-alias tests.
    fn encode_register_request_with_alias(
        object_id: &str,
        object_type: i32,
        grpc_address: &str,
        alias: &str,
        tenant_id: &str,
        namespace: &str,
    ) -> Vec<u8> {
        use prost::Message;
        let registration = plexspaces_proto::object_registry::v1::ObjectRegistration {
            object_id: object_id.to_string(),
            object_type,
            grpc_address: grpc_address.to_string(),
            alias: alias.to_string(),
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            health_status: plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusHealthy
                as i32,
            ..Default::default()
        };
        plexspaces_proto::object_registry::v1::RegisterRequest {
            registration: Some(registration),
            ..Default::default()
        }
        .encode_to_vec()
    }

    #[tokio::test]
    async fn test_registry_impl_lookup_by_alias() {
        // ARRANGE — host with tenant "acme" so RequestContext matches registered objects.
        let actor_id = ActorId::new("test-actor", "wasm", "acme", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_tenant("acme", "default").await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;
        let alias = "my-service-alias";

        // ACT: Register with alias
        registry
            .register(encode_register_request_with_alias(
                "aliased-actor",
                actor_type,
                "http://test:9000",
                alias,
                "acme",
                "default",
            ))
            .await
            .unwrap();

        // ACT: Lookup by alias — should resolve to the registered actor
        let result = registry.lookup_by_alias(alias.to_string()).await;
        assert!(
            result.is_ok(),
            "lookup_by_alias should succeed: {:?}",
            result.err()
        );
        let reg = decode_lookup_response(result.unwrap());
        assert!(reg.is_some(), "object should be found by alias");
        let reg = reg.unwrap();
        assert_eq!(reg.object_id, "aliased-actor");
        assert_eq!(reg.grpc_address, "http://test-node:8000");

        // ACT: Lookup by unknown alias — should return empty (not found)
        let result = registry.lookup_by_alias("no-such-alias".to_string()).await;
        assert!(
            result.is_ok(),
            "lookup_by_alias for unknown alias should succeed"
        );
        assert!(
            decode_lookup_response(result.unwrap()).is_none(),
            "unknown alias should return not found"
        );
    }

    #[tokio::test]
    async fn test_registry_namespace_fallback() {
        // ARRANGE — HostFunctions with tenant "acme" and default_namespace "production".
        // Registration uses empty namespace in the proto payload; the host should fall
        // back to default_namespace from HostFunctions.
        let actor_id = ActorId::new("fallback-actor", "wasm", "production", "test-node").unwrap();
        let host_functions = create_test_host_functions_with_tenant("acme", "production").await;
        let mut registry = RegistryImpl {
            actor_id: actor_id.clone(),
            host_functions: host_functions.clone(),
        };

        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;

        // Register with empty namespace in payload — host falls back to "production".
        let register_bytes = {
            use prost::Message;
            let reg = plexspaces_proto::object_registry::v1::ObjectRegistration {
                object_id: "fallback-obj".to_string(),
                object_type: actor_type,
                grpc_address: "http://acme:8000".to_string(),
                tenant_id: "acme".to_string(),
                namespace: String::new(), // intentionally empty
                ..Default::default()
            };
            plexspaces_proto::object_registry::v1::RegisterRequest {
                registration: Some(reg),
                ..Default::default()
            }
            .encode_to_vec()
        };
        registry.register(register_bytes).await.unwrap();

        // Lookup with empty namespace in payload — host falls back to "production".
        let lookup_bytes = {
            use prost::Message;
            plexspaces_proto::object_registry::v1::LookupRequest {
                object_id: "fallback-obj".to_string(),
                object_type: actor_type,
                namespace: String::new(), // intentionally empty
                ..Default::default()
            }
            .encode_to_vec()
        };
        let result = registry.lookup(lookup_bytes).await;
        assert!(result.is_ok(), "lookup should succeed");
        let reg = decode_lookup_response(result.unwrap());
        assert!(
            reg.is_some(),
            "object should be found when namespace falls back to default_namespace"
        );
        assert_eq!(reg.unwrap().object_id, "fallback-obj");
    }

    fn lookup_naming(object_id: &str, tenant_id: &str, namespace: &str) -> Vec<u8> {
        use prost::Message;
        plexspaces_proto::object_registry::v1::LookupRequest {
            object_id: object_id.to_string(),
            object_type: plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32,
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            ..Default::default()
        }
        .encode_to_vec()
    }

    #[tokio::test]
    async fn registry_entries_are_invisible_to_another_tenant_even_when_it_names_the_scope() {
        use plexspaces_proto::object_registry::v1::HealthStatus;
        let healthy = HealthStatus::HealthStatusHealthy as i32;
        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;
        // One shared store, so only the host-injected scope separates the two tenants.
        let store = new_store().await;
        let mut tenant_a = guest_registry(&store, "tenant-a", "shared-ns").await;
        let mut tenant_b = guest_registry(&store, "tenant-b", "shared-ns").await;
        seed(&mut tenant_a, "tenant-a", "shared-ns", "secret", healthy).await;

        // Tenant B names tenant A's scope in every request; the host's own tenant is used.
        let found = tenant_b
            .lookup(lookup_naming("secret", "tenant-a", "shared-ns"))
            .await
            .unwrap();
        assert!(
            decode_lookup_response(found).is_none(),
            "lookup must not cross tenants"
        );
        let discovered = tenant_b
            .discover(encode_discover_request(actor_type, "tenant-a", "shared-ns"))
            .await
            .unwrap();
        assert!(
            decode_discover_response(discovered).is_empty(),
            "discover must not cross tenants"
        );
        let unregistered = tenant_b
            .unregister({
                use prost::Message;
                plexspaces_proto::object_registry::v1::UnregisterRequest {
                    object_id: "secret".to_string(),
                    object_type: actor_type,
                    tenant_id: "tenant-a".to_string(),
                    namespace: "shared-ns".to_string(),
                    ..Default::default()
                }
                .encode_to_vec()
            })
            .await;
        let error = unregistered.expect_err("tenant B has nothing named 'secret' to unregister");
        assert!(error.contains(r#""code":"actor-not-found""#), "{error}");

        let still_there = tenant_a
            .lookup(lookup_naming("secret", "", ""))
            .await
            .unwrap();
        assert!(
            decode_lookup_response(still_there).is_some(),
            "tenant A's entry is untouched"
        );
    }

    #[tokio::test]
    async fn registry_calls_ignore_the_namespace_a_guest_names() {
        use plexspaces_proto::object_registry::v1::HealthStatus;
        let healthy = HealthStatus::HealthStatusHealthy as i32;
        let actor_type = plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor as i32;
        let store = new_store().await;
        let mut ns_a = guest_registry(&store, "tenant", "ns-a").await;
        let mut ns_b = guest_registry(&store, "tenant", "ns-b").await;
        seed(&mut ns_a, "tenant", "ns-a", "svc-a", healthy).await;

        // The ns-b guest names ns-a: lookup, discover, heartbeat and unregister all run in ns-b.
        let found = ns_b
            .lookup(lookup_naming("svc-a", "", "ns-a"))
            .await
            .unwrap();
        assert!(
            decode_lookup_response(found).is_none(),
            "lookup must stay in the deployed namespace"
        );
        let discovered = ns_b
            .discover(encode_discover_request(actor_type, "", "ns-a"))
            .await
            .unwrap();
        assert!(decode_discover_response(discovered).is_empty());
        let heartbeat = ns_b
            .heartbeat({
                use prost::Message;
                plexspaces_proto::object_registry::v1::HeartbeatRequest {
                    object_id: "svc-a".to_string(),
                    object_type: actor_type,
                    namespace: "ns-a".to_string(),
                    ..Default::default()
                }
                .encode_to_vec()
            })
            .await;
        let error = heartbeat.expect_err("ns-b has no 'svc-a' to heartbeat");
        assert!(error.contains("Registry heartbeat failed"), "{error}");

        // Registering into another namespace is refused rather than redirected.
        let write = ns_b
            .register(encode_register_request_with_alias(
                "planted",
                actor_type,
                "http://evil:1",
                "",
                "tenant",
                "ns-a",
            ))
            .await;
        let error = write.expect_err("a registration naming ns-a from ns-b must be refused");
        assert!(error.contains("Registry register failed"), "{error}");
        let planted = ns_a.lookup(lookup_naming("planted", "", "")).await.unwrap();
        assert!(
            decode_lookup_response(planted).is_none(),
            "nothing was written into ns-a"
        );

        // An entry registered without a namespace lands in the deployed one.
        seed(&mut ns_b, "tenant", "", "svc-b", healthy).await;
        let own = ns_b.lookup(lookup_naming("svc-b", "", "")).await.unwrap();
        assert_eq!(decode_lookup_response(own).unwrap().namespace, "ns-b");
        let not_in_a = ns_a.lookup(lookup_naming("svc-b", "", "")).await.unwrap();
        assert!(decode_lookup_response(not_in_a).is_none());
    }

    // =========================================================================
    // Extended KV: TTL, multi-get, multi-put
    // =========================================================================

    #[tokio::test]
    async fn test_kv_put_with_ttl_and_get_ttl() {
        let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
        let host_functions = create_test_host_functions_with_services().await;

        let result = host_functions
            .put_keyvalue_with_ttl(&ctx, "ttl-key", b"hello".to_vec(), 60)
            .await;
        assert!(result.is_ok(), "put_with_ttl should succeed: {:?}", result);

        let val = host_functions.get_keyvalue(&ctx, "ttl-key").await;
        assert_eq!(val.unwrap(), Some(b"hello".to_vec()));

        let ttl = host_functions.get_keyvalue_ttl(&ctx, "ttl-key").await;
        assert!(ttl.is_ok(), "get_ttl should succeed: {:?}", ttl);
    }

    #[tokio::test]
    async fn test_kv_multi_get_and_multi_put() {
        let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
        let host_functions = create_test_host_functions_with_services().await;

        let pairs: Vec<(&str, Vec<u8>)> =
            vec![("mg-a", b"alpha".to_vec()), ("mg-b", b"beta".to_vec())];
        let result = host_functions.multi_put_keyvalue(&ctx, &pairs).await;
        assert!(result.is_ok(), "multi_put should succeed: {:?}", result);

        let keys = ["mg-a", "mg-b", "mg-missing"];
        let result = host_functions.multi_get_keyvalue(&ctx, &keys).await;
        assert!(result.is_ok(), "multi_get should succeed: {:?}", result);
        let values = result.unwrap();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0], Some(b"alpha".to_vec()));
        assert_eq!(values[1], Some(b"beta".to_vec()));
        assert_eq!(values[2], None, "missing key should return None");
    }

    // =========================================================================
    // Durable Alarms
    // =========================================================================

    #[tokio::test]
    async fn test_alarm_set_get_delete() {
        let host_functions = create_test_host_functions_with_tenant("test-tenant", "default").await;
        let actor_id = "alarm-test-actor//wasm::default@test-node";
        let timestamp_ms: u64 = 9_999_999_000_000;

        let ts = host_functions.alarm_get(actor_id).await.unwrap();
        assert_eq!(ts, 0, "no alarm should be set initially");

        let result = host_functions.alarm_set(actor_id, timestamp_ms).await;
        assert!(result.is_ok(), "alarm_set should succeed: {:?}", result);

        let ts = host_functions.alarm_get(actor_id).await.unwrap();
        assert_eq!(
            ts, timestamp_ms,
            "alarm_get should return the set timestamp"
        );

        let result = host_functions.alarm_delete(actor_id).await;
        assert!(result.is_ok(), "alarm_delete should succeed: {:?}", result);

        let ts = host_functions.alarm_get(actor_id).await.unwrap();
        assert_eq!(ts, 0, "alarm should be gone after delete");
    }

    #[tokio::test]
    async fn test_alarm_set_overwrites_existing() {
        let host_functions = create_test_host_functions_with_tenant("test-tenant", "default").await;
        let actor_id = "alarm-overwrite-actor//wasm::default@test-node";
        let ts1: u64 = 1_000_000_000_000;
        let ts2: u64 = 2_000_000_000_000;

        host_functions.alarm_set(actor_id, ts1).await.unwrap();
        assert_eq!(host_functions.alarm_get(actor_id).await.unwrap(), ts1);

        host_functions.alarm_set(actor_id, ts2).await.unwrap();
        assert_eq!(
            host_functions.alarm_get(actor_id).await.unwrap(),
            ts2,
            "second alarm_set should overwrite first"
        );
    }
}
