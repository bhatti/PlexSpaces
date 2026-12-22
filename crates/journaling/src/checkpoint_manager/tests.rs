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

//! Unit tests for [`CheckpointManager`]: interval scheduling, retention and truncation,
//! compression round trips, schema versions.

use super::*;
use crate::{Entry, JournalEntry, SqliteJournalStorage};
use plexspaces_common::RequestContextExt;
use std::collections::HashMap;

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
}

fn config(entry_interval: u64) -> CheckpointConfig {
    CheckpointConfig {
        enabled: true,
        entry_interval,
        time_interval: None,
        compression: CompressionType::CompressionTypeNone as i32,
        retention_count: 0,
        auto_truncate: false,
        async_checkpointing: false,
        metadata: HashMap::new(),
    }
}

async fn storage() -> Arc<dyn JournalStorage> {
    Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
}

async fn manager(config: CheckpointConfig) -> (CheckpointManager, Arc<dyn JournalStorage>) {
    let storage = storage().await;
    (
        CheckpointManager::new(Arc::clone(&storage), ctx(), "actor-1", config, 1),
        storage,
    )
}

#[tokio::test]
async fn new_manager_has_empty_stats() {
    let (manager, _) = manager(config(100)).await;

    let stats = manager.stats();

    assert_eq!(stats.checkpoints_created, 0);
    assert_eq!(stats.last_checkpoint_size, 0);
    assert!(stats.avg_checkpoint_duration.is_none());
    assert_eq!(manager.schema_version(), 1);
    assert_eq!(manager.last_checkpoint_sequence(), 0);
}

#[tokio::test]
async fn entry_interval_is_measured_from_the_last_checkpoint() {
    let (manager, storage) = manager(config(10)).await;

    assert_eq!(manager.maybe_checkpoint(5, vec![1]).await.unwrap(), None);
    assert_eq!(
        manager
            .maybe_checkpoint(15, vec![1, 2, 3, 4])
            .await
            .unwrap(),
        Some(15)
    );
    assert_eq!(
        manager.maybe_checkpoint(24, vec![1]).await.unwrap(),
        None,
        "only 9 entries since 15"
    );
    assert_eq!(
        manager.maybe_checkpoint(25, vec![1]).await.unwrap(),
        Some(25)
    );

    assert_eq!(manager.stats().checkpoints_created, 2);
    assert_eq!(manager.last_checkpoint_sequence(), 25);
    assert_eq!(
        storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .unwrap()
            .sequence,
        25
    );
}

#[tokio::test]
async fn disabled_manager_never_checkpoints() {
    let mut disabled = config(1);
    disabled.enabled = false;
    let (manager, storage) = manager(disabled).await;

    assert!(!manager.is_due(100));
    assert_eq!(manager.maybe_checkpoint(100, vec![1]).await.unwrap(), None);
    assert!(matches!(
        storage.get_latest_checkpoint(&ctx(), "actor-1").await,
        Err(JournalError::CheckpointNotFound(id)) if id == "actor-1"
    ));
}

#[tokio::test]
async fn time_interval_triggers_without_an_entry_interval() {
    let mut zero_elapsed = config(0);
    zero_elapsed.time_interval = Some(prost_types::Duration {
        seconds: 0,
        nanos: 0,
    });
    let (due, _) = manager(zero_elapsed).await;
    assert!(due.is_due(1));

    let mut far = config(0);
    far.time_interval = Some(prost_types::Duration {
        seconds: 3_600,
        nanos: 0,
    });
    let (not_due, _) = manager(far).await;
    assert!(!not_due.is_due(1_000_000));
}

#[tokio::test]
async fn seeding_measures_the_next_interval_from_the_restored_checkpoint() {
    let (manager, _) = manager(config(10)).await;

    manager.seed_last_checkpoint(100);

    assert_eq!(manager.last_checkpoint_sequence(), 100);
    assert!(!manager.is_due(109));
    assert!(manager.is_due(110));
}

#[tokio::test]
async fn save_checkpoint_now_ignores_the_interval_but_not_duplicates() {
    let (manager, storage) = manager(config(1_000)).await;

    assert_eq!(
        manager.save_checkpoint_now(3, vec![9]).await.unwrap(),
        Some(3)
    );
    assert_eq!(
        manager.save_checkpoint_now(3, vec![9]).await.unwrap(),
        None,
        "already checkpointed"
    );
    assert_eq!(
        manager.save_checkpoint_now(4, vec![9, 9]).await.unwrap(),
        Some(4)
    );

    assert_eq!(manager.stats().checkpoints_created, 2);
    assert_eq!(
        storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .unwrap()
            .state_data,
        vec![9, 9]
    );
}

#[tokio::test]
async fn retention_prunes_older_checkpoints() {
    let mut retained = config(1);
    retained.retention_count = 2;
    let (manager, storage) = manager(retained).await;

    for sequence in 1..=5 {
        manager
            .save_checkpoint_now(sequence, vec![sequence as u8])
            .await
            .unwrap();
    }

    assert_eq!(
        storage
            .get_stats(&ctx(), Some("actor-1"))
            .await
            .unwrap()
            .total_checkpoints,
        2
    );
}

#[tokio::test]
async fn zero_retention_keeps_every_checkpoint() {
    let (manager, storage) = manager(config(1)).await;

    for sequence in 1..=3 {
        manager
            .save_checkpoint_now(sequence, vec![1])
            .await
            .unwrap();
    }

    assert_eq!(
        storage
            .get_stats(&ctx(), Some("actor-1"))
            .await
            .unwrap()
            .total_checkpoints,
        3
    );
}

#[tokio::test]
async fn auto_truncate_removes_entries_up_to_the_checkpoint() {
    let mut truncating = config(1);
    truncating.auto_truncate = true;
    let (manager, storage) = manager(truncating).await;
    for sequence in 1..=6 {
        storage
            .append_entry(
                &ctx(),
                &JournalEntry {
                    id: ulid::Ulid::new().to_string(),
                    actor_id: "actor-1".to_string(),
                    sequence,
                    timestamp: None,
                    correlation_id: String::new(),
                    entry: Some(Entry::MessageProcessed(Default::default())),
                },
            )
            .await
            .unwrap();
    }

    manager.save_checkpoint_now(4, vec![1]).await.unwrap();

    let remaining = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        remaining.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [5, 6]
    );
    assert_eq!(manager.stats().entries_truncated, 4);
}

#[tokio::test]
async fn stats_report_the_mean_duration_and_latest_size() {
    let (manager, _) = manager(config(1)).await;
    manager.save_checkpoint_now(1, vec![0; 8]).await.unwrap();
    manager.save_checkpoint_now(2, vec![0; 3]).await.unwrap();

    let stats = manager.stats();

    assert_eq!(stats.checkpoints_created, 2);
    assert_eq!(stats.last_checkpoint_size, 3);
    assert!(stats.avg_checkpoint_duration.is_some());
    assert!(stats.last_checkpoint_at.is_some());
}

#[tokio::test]
async fn uncompressed_round_trip_and_schema_version_stamp() {
    let (manager, storage) = manager(config(1)).await;

    manager.save_checkpoint_now(1, vec![1, 2, 3]).await.unwrap();

    let stored = storage
        .get_latest_checkpoint(&ctx(), "actor-1")
        .await
        .unwrap();
    assert_eq!(stored.state_data, vec![1, 2, 3]);
    assert_eq!(stored.state_schema_version, 1);
    assert_eq!(
        manager
            .load_validated_checkpoint()
            .await
            .unwrap()
            .state_data,
        vec![1, 2, 3]
    );
}

#[cfg(any(feature = "compression-zstd", feature = "compression-snappy"))]
async fn assert_compression_round_trip(compression: CompressionType) {
    let code = compression as i32;
    let mut compressing = config(1);
    compressing.compression = code;
    let (manager, storage) = manager(compressing).await;
    let state: Vec<u8> = (0..4096).map(|i| (i % 7) as u8).collect();

    manager.save_checkpoint_now(1, state.clone()).await.unwrap();

    let stored = storage
        .get_latest_checkpoint(&ctx(), "actor-1")
        .await
        .unwrap();
    assert_eq!(stored.compression, code);
    assert!(
        stored.state_data.len() < state.len(),
        "the stored state is smaller"
    );
    let loaded = manager.load_validated_checkpoint().await.unwrap();
    assert_eq!(loaded.state_data, state);
    assert_eq!(
        loaded.compression,
        CompressionType::CompressionTypeNone as i32
    );

    // Loading follows the compression the checkpoint was written with, not the current setting.
    let uncompressed = CheckpointManager::new(Arc::clone(&storage), ctx(), "actor-1", config(1), 1);
    assert_eq!(
        uncompressed
            .load_validated_checkpoint()
            .await
            .unwrap()
            .state_data,
        state
    );

    let mut corrupt = stored;
    corrupt.state_data = vec![0xFF; 16];
    assert!(matches!(
        manager.decode_checkpoint(corrupt),
        Err(JournalError::Decompression(_))
    ));
}

#[cfg(feature = "compression-zstd")]
#[tokio::test]
async fn zstd_round_trip() {
    assert_compression_round_trip(CompressionType::CompressionTypeZstd).await;
}

#[cfg(feature = "compression-snappy")]
#[tokio::test]
async fn snappy_round_trip() {
    assert_compression_round_trip(CompressionType::CompressionTypeSnappy).await;
}

#[cfg(not(feature = "compression-zstd"))]
#[tokio::test]
async fn zstd_without_its_feature_is_an_error() {
    let mut compressing = config(1);
    compressing.compression = CompressionType::CompressionTypeZstd as i32;
    let (manager, _) = manager(compressing).await;

    assert!(matches!(
        manager.save_checkpoint_now(1, vec![1]).await,
        Err(JournalError::Compression(_))
    ));
}

#[tokio::test]
async fn unknown_compression_is_an_error() {
    let mut unknown = config(1);
    unknown.compression = 99;
    let (manager, _) = manager(unknown).await;

    assert!(matches!(
        manager.save_checkpoint_now(1, vec![1]).await,
        Err(JournalError::Compression(_))
    ));
}

fn checkpoint_with_version(version: u32) -> Checkpoint {
    Checkpoint {
        actor_id: "actor-1".to_string(),
        sequence: 1,
        timestamp: None,
        state_data: vec![],
        compression: CompressionType::CompressionTypeNone as i32,
        metadata: HashMap::new(),
        state_schema_version: version,
    }
}

#[tokio::test]
async fn schema_version_rules() {
    let storage = storage().await;
    let manager = CheckpointManager::new(storage, ctx(), "actor-1", config(1), 3);

    for accepted in [1, 2, 3] {
        manager
            .validate_checkpoint_version(&checkpoint_with_version(accepted))
            .unwrap();
    }
    for rejected in [0, 4] {
        assert!(matches!(
            manager.validate_checkpoint_version(&checkpoint_with_version(rejected)),
            Err(JournalError::IncompatibleSchemaVersion { checkpoint_version, current_version: 3, .. })
                if checkpoint_version == rejected
        ));
    }
}

#[tokio::test]
async fn load_validated_checkpoint_reports_missing_and_incompatible() {
    let (manager, storage) = manager(config(1)).await;
    assert!(matches!(
        manager.load_validated_checkpoint().await,
        Err(JournalError::CheckpointNotFound(_))
    ));

    storage
        .save_checkpoint(&ctx(), &checkpoint_with_version(2))
        .await
        .unwrap();
    assert!(matches!(
        manager.load_validated_checkpoint().await,
        Err(JournalError::IncompatibleSchemaVersion { .. })
    ));
}
