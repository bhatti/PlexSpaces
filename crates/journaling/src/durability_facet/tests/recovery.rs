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

//! Recovery scenarios: replay ordering and failure handling, checkpoint restore, sequence
//! restore, schema version checks, checkpoint triggers, retention, truncation, compression and
//! durable promises.

use super::*;
use crate::StateLoader;
use std::sync::Mutex;

/// Replay handler that records the message types it is asked to replay and fails on the ones
/// listed in `failing`.
pub(super) struct RecordingHandler {
    replayed: Mutex<Vec<String>>,
    failing: Vec<&'static str>,
}

impl RecordingHandler {
    pub(super) fn new(failing: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            replayed: Mutex::new(Vec::new()),
            failing: failing.to_vec(),
        })
    }

    pub(super) fn replayed(&self) -> Vec<String> {
        self.replayed.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ReplayHandler for Arc<RecordingHandler> {
    async fn replay_message(
        &self,
        message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let failing = self.failing.contains(&message.message_type.as_str());
        self.replayed.lock().unwrap().push(message.message_type);
        if failing {
            return Err("boom".into());
        }
        Ok(())
    }
}

/// Journals `methods` as successful messages for "actor-1" with a first, replay-less facet and
/// detaches it, leaving the journal ready for a recovering facet.
async fn journal_then_detach(storage: &Arc<dyn JournalStorage>, methods: &[&str]) {
    let mut first = attached(storage, json!({"replay_on_activation": false})).await;
    for method in methods {
        process(&first, method).await;
    }
    first.on_detach("actor-1").await.unwrap();
}

async fn save_checkpoint(storage: &Arc<dyn JournalStorage>, sequence: u64, state: Vec<u8>) {
    storage
        .save_checkpoint(
            &ctx(),
            &Checkpoint {
                actor_id: "actor-1".to_string(),
                sequence,
                timestamp: None,
                state_data: state,
                compression: CompressionType::CompressionTypeNone as i32,
                metadata: HashMap::new(),
                state_schema_version: 1,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn replay_handler_receives_messages_in_journal_order() {
    let storage = sqlite().await;
    journal_then_detach(&storage, &["a", "b", "c"]).await;

    let mut second = new_facet(&storage, json!({}));
    let handler = RecordingHandler::new(&[]);
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(handler.replayed(), ["a", "b", "c"]);
    assert_eq!(second.context.current_sequence(), 6);
}

#[tokio::test]
async fn replay_hooks_bracket_the_replay() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    struct Hooks {
        replaying: Arc<AtomicBool>,
        starts: Arc<AtomicU32>,
        ends: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl ReplayHandler for Hooks {
        async fn on_replay_start(&self) {
            self.replaying.store(true, Ordering::Release);
            self.starts.fetch_add(1, Ordering::Relaxed);
        }
        async fn on_replay_end(&self) {
            self.replaying.store(false, Ordering::Release);
            self.ends.fetch_add(1, Ordering::Relaxed);
        }
        async fn replay_message(
            &self,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            assert!(
                self.replaying.load(Ordering::Acquire),
                "hooks must bracket replay_message"
            );
            Ok(())
        }
    }

    let storage = sqlite().await;
    journal_then_detach(&storage, &["a", "b"]).await;
    let (replaying, starts, ends) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicU32::new(0)),
    );
    let mut second = new_facet(&storage, json!({}));
    second
        .set_replay_handler(Box::new(Hooks {
            replaying: replaying.clone(),
            starts: starts.clone(),
            ends: ends.clone(),
        }))
        .await;

    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(
        (starts.load(Ordering::Relaxed), ends.load(Ordering::Relaxed)),
        (1, 1)
    );
    assert!(!replaying.load(Ordering::Acquire));
}

#[tokio::test]
async fn genuine_replay_failure_fails_attach_and_still_ends_replay() {
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Failing(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl ReplayHandler for Failing {
        async fn on_replay_end(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        async fn replay_message(
            &self,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("boom".into())
        }
    }

    let storage = sqlite().await;
    journal_then_detach(&storage, &["a"]).await;
    let ends = Arc::new(AtomicU32::new(0));
    let mut second = new_facet(&storage, json!({}));
    second
        .set_replay_handler(Box::new(Failing(ends.clone())))
        .await;

    let err = second.on_attach("actor-1", scope()).await.unwrap_err();

    assert!(err.to_string().contains("failed: boom"), "{err}");
    assert_eq!(ends.load(Ordering::Relaxed), 1);
    assert!(second.attached.is_none());
}

#[tokio::test]
async fn a_message_that_failed_is_not_rerun_and_does_not_break_recovery() {
    let storage = sqlite().await;
    let mut first = attached(&storage, json!({"replay_on_activation": false})).await;
    process(&first, "a").await;
    process_failing(&first, "poison", "handler exploded").await;
    process(&first, "c").await;
    first.on_detach("actor-1").await.unwrap();

    // The handler would fail "poison" again, so re-running it would fail activation.
    let mut second = new_facet(&storage, json!({}));
    let handler = RecordingHandler::new(&["poison"]);
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(handler.replayed(), ["a", "c"]);
    assert_eq!(second.context.current_sequence(), 6);
}

#[tokio::test]
async fn in_flight_message_is_replayed_once_and_closed() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    process(&first, "a").await;
    // The process dies after journaling the receipt and before the handler finishes.
    first
        .before_method("cut_off", &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let handler = RecordingHandler::new(&[]);
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(handler.replayed(), ["a", "cut_off"]);
    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        kinds(&entries),
        ["received", "processed", "received", "processed"]
    );
    assert_eq!(second.context.current_sequence(), 4);
}

#[tokio::test]
async fn in_flight_message_that_fails_on_recovery_is_journaled_as_failed() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    first
        .before_method("cut_off", &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let handler = RecordingHandler::new(&["cut_off"]);
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();
    second.on_detach("actor-1").await.unwrap();

    let mut third = new_facet(&storage, json!({}));
    let again = RecordingHandler::new(&["cut_off"]);
    third.set_replay_handler(Box::new(again.clone())).await;
    third.on_attach("actor-1", scope()).await.unwrap();
    assert!(
        again.replayed().is_empty(),
        "a message recorded as failed is not re-run"
    );
}

#[tokio::test]
async fn checkpoint_state_is_restored_and_only_the_delta_replayed() {
    let storage = sqlite().await;
    journal_then_detach(&storage, &["a", "b"]).await;
    save_checkpoint(&storage, 2, vec![9, 9]).await;

    let mut second = new_facet(&storage, json!({}));
    let adapter = FixedStateAdapter::new();
    let handler = RecordingHandler::new(&[]);
    second
        .set_checkpoint_state_adapter(Box::new(adapter.clone()))
        .await;
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(*adapter.restored.lock().unwrap(), vec![vec![9u8, 9]]);
    assert_eq!(
        handler.replayed(),
        ["b"],
        "only entries after the checkpoint are replayed"
    );
    assert_eq!(second.context.current_sequence(), 4);
    assert_eq!(
        second
            .attached
            .as_ref()
            .unwrap()
            .checkpoints
            .last_checkpoint_sequence(),
        2
    );
}

#[tokio::test]
async fn state_loader_restores_the_checkpoint_when_there_is_no_adapter() {
    struct Loader {
        restored: Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl StateLoader for Arc<Loader> {
        fn deserialize(&self, state_data: &[u8]) -> JournalResult<Value> {
            serde_json::from_slice(state_data)
                .map_err(|e| JournalError::Serialization(e.to_string()))
        }
        async fn restore_state(&self, state: &Value) -> JournalResult<()> {
            self.restored.lock().unwrap().push(state.clone());
            Ok(())
        }
        fn schema_version(&self) -> u32 {
            1
        }
    }

    let storage = sqlite().await;
    journal_then_detach(&storage, &["a"]).await;
    save_checkpoint(&storage, 2, br#"{"count":5}"#.to_vec()).await;
    let loader = Arc::new(Loader {
        restored: Mutex::new(Vec::new()),
    });
    let mut second = new_facet(&storage, json!({}));
    second.set_state_loader(Box::new(loader.clone())).await;

    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(*loader.restored.lock().unwrap(), vec![json!({"count": 5})]);
}

#[tokio::test]
async fn attach_rejects_newer_and_unversioned_checkpoints() {
    for (schema_version, label) in [(2u32, "newer"), (0u32, "unversioned")] {
        let storage = sqlite().await;
        storage
            .save_checkpoint(
                &ctx(),
                &Checkpoint {
                    actor_id: "actor-1".to_string(),
                    sequence: 1,
                    timestamp: None,
                    state_data: vec![],
                    compression: CompressionType::CompressionTypeNone as i32,
                    metadata: HashMap::new(),
                    state_schema_version: schema_version,
                },
            )
            .await
            .unwrap();
        let mut facet = new_facet(&storage, json!({}));

        let err = facet.on_attach("actor-1", scope()).await.unwrap_err();

        assert!(
            err.to_string()
                .contains("Incompatible checkpoint schema version"),
            "{label}: {err}"
        );
    }
}

#[tokio::test]
async fn an_empty_delta_continues_from_the_checkpoint_sequence() {
    let storage = sqlite().await;
    save_checkpoint(&storage, 10, vec![1]).await;
    let mut facet = new_facet(&storage, json!({"replay_on_activation": false}));

    facet.on_attach("actor-1", scope()).await.unwrap();
    process(&facet, "next").await;

    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        entries.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [11, 12]
    );
}

#[tokio::test]
async fn a_truncated_journal_never_reuses_sequences() {
    let storage = sqlite().await;
    let mut first = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 4, "auto_truncate": true}),
    );
    first
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    first.on_attach("actor-1", scope()).await.unwrap();
    process(&first, "a").await;
    process(&first, "b").await;
    assert!(
        storage
            .replay_from(&ctx(), "actor-1", 0)
            .await
            .unwrap()
            .is_empty(),
        "checkpoint truncated the journal"
    );
    first.on_detach("actor-1").await.unwrap();

    let mut second = new_facet(&storage, json!({"replay_on_activation": false}));
    second.on_attach("actor-1", scope()).await.unwrap();
    process(&second, "c").await;

    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        entries.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [5, 6]
    );
}

#[tokio::test]
async fn periodic_checkpoint_goes_through_the_adapter() {
    let storage = sqlite().await;
    let mut facet = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 4}),
    );
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();

    process(&facet, "a").await;
    process(&facet, "b").await;

    let checkpoint = storage
        .get_latest_checkpoint(&ctx(), "actor-1")
        .await
        .unwrap();
    assert_eq!(checkpoint.sequence, 4);
    assert_eq!(checkpoint.state_data, vec![7, 7, 7]);
    assert_eq!(checkpoint.state_schema_version, 1);
}

#[tokio::test]
async fn stop_checkpoints_regardless_of_the_interval() {
    let storage = sqlite().await;
    let mut facet = new_facet(&storage, json!({"replay_on_activation": false}));
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();
    process(&facet, "a").await;

    facet
        .on_terminate_start("actor-1", &ExitReason::Normal)
        .await
        .unwrap();

    assert_eq!(
        storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .unwrap()
            .sequence,
        2
    );
}

#[tokio::test]
async fn exit_checkpoints_immediately_even_though_the_interval_is_not_reached() {
    let storage = sqlite().await;
    let mut facet = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 100}),
    );
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();
    process(&facet, "a").await;
    assert!(
        matches!(
            storage.get_latest_checkpoint(&ctx(), "actor-1").await,
            Err(JournalError::CheckpointNotFound(id)) if id == "actor-1"
        ),
        "no checkpoint exists before the EXIT signal"
    );

    facet
        .on_exit("actor-1", "linked-actor", &ExitReason::Normal)
        .await
        .unwrap();

    let checkpoint = storage
        .get_latest_checkpoint(&ctx(), "actor-1")
        .await
        .unwrap();
    assert_eq!(checkpoint.sequence, 2);
    assert_eq!(
        checkpoint.state_data,
        vec![7, 7, 7],
        "state is captured from the actor, never empty"
    );

    // The stop that follows an EXIT at the same sequence does not write a second checkpoint.
    facet
        .on_terminate_start("actor-1", &ExitReason::Normal)
        .await
        .unwrap();
    assert_eq!(
        facet
            .attached
            .as_ref()
            .unwrap()
            .checkpoints
            .stats()
            .checkpoints_created,
        1
    );
}

#[tokio::test]
async fn retention_keeps_only_the_newest_checkpoints() {
    let storage = sqlite().await;
    let mut facet = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 2, "checkpoint_retention_count": 2}),
    );
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();

    for method in ["a", "b", "c", "d"] {
        process(&facet, method).await;
    }

    let stats = storage.get_stats(&ctx(), Some("actor-1")).await.unwrap();
    assert_eq!(
        stats.total_checkpoints, 2,
        "4 checkpoints were written, 2 are retained"
    );
    assert_eq!(
        storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .unwrap()
            .sequence,
        8
    );
}

#[tokio::test]
async fn auto_truncate_removes_entries_the_checkpoint_covers() {
    let storage = sqlite().await;
    let mut facet = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 4, "auto_truncate": true}),
    );
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();

    process(&facet, "a").await;
    process(&facet, "b").await;
    process(&facet, "c").await;

    let remaining = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        remaining.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [5, 6]
    );
    assert_eq!(
        facet
            .attached
            .as_ref()
            .unwrap()
            .checkpoints
            .stats()
            .entries_truncated,
        4
    );
}

#[cfg(any(feature = "compression-zstd", feature = "compression-snappy"))]
async fn compressed_checkpoint_round_trip(compression: CompressionType) {
    let code = compression as i32;
    let storage = sqlite().await;
    let config = json!({
        "replay_on_activation": false,
        "checkpoint_interval": 2,
        "compression": code,
    });
    let mut first = new_facet(&storage, config);
    first
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    first.on_attach("actor-1", scope()).await.unwrap();
    process(&first, "a").await;
    let stored = storage
        .get_latest_checkpoint(&ctx(), "actor-1")
        .await
        .unwrap();
    assert_eq!(stored.compression, code);
    assert_ne!(
        stored.state_data,
        vec![7, 7, 7],
        "the stored state is compressed"
    );
    let manual = first.get_latest_checkpoint().await.unwrap().unwrap();
    assert_eq!(
        manual.state_data,
        vec![7, 7, 7],
        "manual loading decompresses too"
    );
    first.on_detach("actor-1").await.unwrap();

    let mut second = new_facet(&storage, json!({"compression": code}));
    let adapter = FixedStateAdapter::new();
    second
        .set_checkpoint_state_adapter(Box::new(adapter.clone()))
        .await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(*adapter.restored.lock().unwrap(), vec![vec![7u8, 7, 7]]);
}

#[cfg(feature = "compression-zstd")]
#[tokio::test]
async fn zstd_compressed_checkpoint_is_restored_decompressed() {
    compressed_checkpoint_round_trip(CompressionType::CompressionTypeZstd).await;
}

#[cfg(feature = "compression-snappy")]
#[tokio::test]
async fn snappy_compressed_checkpoint_is_restored_decompressed() {
    compressed_checkpoint_round_trip(CompressionType::CompressionTypeSnappy).await;
}

#[tokio::test]
async fn promise_lifecycle_and_recovery() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    first.create_promise("p1", None).await.unwrap();
    first
        .create_promise("p2", Some(std::time::Duration::from_secs(5)))
        .await
        .unwrap();
    assert!(matches!(
        first.create_promise("p1", None).await,
        Err(JournalError::Conflict(_))
    ));
    first.resolve_promise("p1", Ok(vec![1, 2])).await.unwrap();
    assert!(matches!(
        first.resolve_promise("p1", Ok(vec![])).await,
        Err(JournalError::Conflict(_))
    ));
    assert!(matches!(
        first.resolve_promise("missing", Ok(vec![])).await,
        Err(JournalError::Conflict(_))
    ));

    let mut second = new_facet(&storage, json!({}));
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(second.get_pending_promises().await.unwrap(), ["p2"]);
    let (result, _) = second.get_promise_result("p1").await.unwrap().unwrap();
    assert_eq!(result, Ok(vec![1, 2]));
    assert!(second.get_promise_result("p2").await.unwrap().is_none());
}

#[tokio::test]
async fn concurrent_creators_of_one_promise_get_exactly_one_success() {
    let storage = sqlite().await;
    let facet = Arc::new(attached(&storage, json!({"replay_on_activation": false})).await);

    let attempts: Vec<_> = (0..16)
        .map(|_| {
            let facet = Arc::clone(&facet);
            tokio::spawn(async move { facet.create_promise("shared", None).await })
        })
        .collect();
    let mut created = 0;
    for attempt in attempts {
        if attempt.await.unwrap().is_ok() {
            created += 1;
        }
    }

    assert_eq!(created, 1);
    let journaled = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(
        kinds(&journaled),
        ["promise_created"],
        "the loser never journals"
    );
}

#[tokio::test]
async fn pending_promises_survive_a_checkpoint_that_truncates_the_journal() {
    let storage = sqlite().await;
    let mut first = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 4, "auto_truncate": true}),
    );
    first
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    first.on_attach("actor-1", scope()).await.unwrap();
    first
        .create_promise("long-lived", Some(std::time::Duration::from_secs(60)))
        .await
        .unwrap();
    first.create_promise("done", None).await.unwrap();
    first.resolve_promise("done", Ok(vec![3])).await.unwrap();
    process(&first, "a").await;
    process(&first, "b").await;
    assert!(
        storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .is_ok(),
        "a checkpoint was taken"
    );
    first.on_detach("actor-1").await.unwrap();

    let mut second = new_facet(&storage, json!({"replay_on_activation": false}));
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(second.get_pending_promises().await.unwrap(), ["long-lived"]);
    second
        .resolve_promise("long-lived", Ok(vec![9]))
        .await
        .unwrap();
}

#[test]
fn resolved_promises_are_bounded_and_evict_the_oldest() {
    let mut promises = promises::Promises::default();
    for i in 0..1_030 {
        promises.resolve(&format!("p{i}"), (Ok(vec![]), Default::default()));
    }
    assert!(promises.resolved.len() <= 1_024);
    assert!(!promises.resolved.contains_key("p0"));
    assert!(promises.resolved.contains_key("p1029"));
}

#[tokio::test]
async fn promises_and_manual_checkpoint_access_require_attach() {
    let storage = sqlite().await;
    let facet = new_facet(&storage, json!({}));

    assert!(matches!(
        facet.create_promise("p", None).await,
        Err(JournalError::NotAttached)
    ));
    assert!(matches!(
        facet.get_latest_checkpoint().await,
        Err(JournalError::NotAttached)
    ));
}
