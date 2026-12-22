// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Tests for journal truncation behavior with auto_truncate enabled

#[cfg(feature = "sqlite-backend")]
mod sqlite_tests {
    use crate::suite::test_ctx;
    use plexspaces_journaling::sql::SqliteJournalStorage;
    use plexspaces_journaling::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Helper to create a test SQLite storage (in-memory)
    async fn create_test_storage() -> Arc<dyn JournalStorage> {
        Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
    }

    use plexspaces_proto::prost_types;
    use std::time::SystemTime;

    /// Test: A checkpoint at sequence N truncates every entry up to and including N, since the
    /// checkpoint covers them and recovery replays from N + 1
    #[tokio::test]
    async fn test_truncation_removes_entries_covered_by_checkpoint() {
        let storage = create_test_storage().await;
        let actor_id = "test-truncate-preserve";

        let checkpoint_config = CheckpointConfig {
            enabled: true,
            entry_interval: 10u64,
            time_interval: None,
            compression: CompressionType::CompressionTypeNone as i32,
            retention_count: 2,
            auto_truncate: true,
            async_checkpointing: false,
            metadata: HashMap::new(),
        };

        let checkpoint_manager =
            CheckpointManager::new(storage.clone(), test_ctx(), actor_id, checkpoint_config, 1);

        // Create entries 1-10
        for i in 1..=10 {
            let entry = JournalEntry {
                id: ulid::Ulid::new().to_string(),
                actor_id: actor_id.to_string(),
                sequence: i,
                timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
                correlation_id: String::new(),
                entry: Some(
                    plexspaces_proto::v1::journaling::journal_entry::Entry::MessageReceived(
                        MessageReceived {
                            message_id: format!("msg-{}", i),
                            sender_id: "sender".to_string(),
                            message_type: "test".to_string(),
                            payload: b"test".to_vec(),
                            metadata: Default::default(),
                        },
                    ),
                ),
            };
            storage.append_entry(&test_ctx(), &entry).await.unwrap();
        }

        storage.flush().await.unwrap();

        // Trigger checkpoint at sequence 10
        let state_data = b"state".to_vec();
        checkpoint_manager
            .maybe_checkpoint(10, state_data)
            .await
            .unwrap();

        storage.flush().await.unwrap();

        // Verify: every entry up to the checkpoint is gone, the checkpoint remains
        let entries = storage.replay_from(&test_ctx(), actor_id, 0).await.unwrap();
        assert!(
            entries.is_empty(),
            "entries covered by the checkpoint are truncated"
        );
        let checkpoint = storage
            .get_latest_checkpoint(&test_ctx(), actor_id)
            .await
            .unwrap();
        assert_eq!(checkpoint.sequence, 10);
    }
}
