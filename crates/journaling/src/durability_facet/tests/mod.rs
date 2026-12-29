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

//! Unit tests for the durability facet: configuration, attach/detach, per-message journaling,
//! failure journaling, checkpoint triggers and metrics. Recovery scenarios live in `recovery`,
//! `ctx.run` side effects in `side_effects`.

mod faulty;
mod on_change;
mod recovery;
mod side_effects;

use super::*;
use crate::{
    CompressionType, Entry, JournalEntry, ProcessingResult, SideEffectType, SqliteJournalStorage,
};
use faulty::FaultyStorage;
use plexspaces_common::RequestContextExt;
use plexspaces_facet::{ErrorHandling, ExitReason, Facet};
use serde_json::json;
use std::collections::HashMap;

pub(super) async fn sqlite() -> Arc<dyn JournalStorage> {
    Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
}

/// Attach config carrying the tenant and namespace the facet container would inject.
pub(super) fn scope() -> Value {
    json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"})
}

/// Request context equal to the one the facet derives from [`scope`], for inspecting storage.
pub(super) fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string())
}

/// A facet for `config` that is not attached yet.
pub(super) fn new_facet(storage: &Arc<dyn JournalStorage>, config: Value) -> DurabilityFacet {
    DurabilityFacet::new(Arc::clone(storage), config, 50)
}

/// A facet for `config` attached as "actor-1".
pub(super) async fn attached(storage: &Arc<dyn JournalStorage>, config: Value) -> DurabilityFacet {
    let mut facet = new_facet(storage, config);
    facet.on_attach("actor-1", scope()).await.unwrap();
    facet
}

/// Runs one message through the facet the way the actor loop does for a successful handler.
pub(super) async fn process(facet: &DurabilityFacet, method: &str) {
    let headers = HashMap::new();
    facet.before_method(method, &[], &headers).await.unwrap();
    facet
        .after_method(method, &[], &[], &headers)
        .await
        .unwrap();
}

/// Runs one message whose handler fails.
pub(super) async fn process_failing(facet: &DurabilityFacet, method: &str, error: &str) {
    facet
        .before_method(method, &[], &HashMap::new())
        .await
        .unwrap();
    facet.on_error(method, error).await.unwrap();
}

/// Short names of the journal entry kinds, in order.
pub(super) fn kinds(entries: &[JournalEntry]) -> Vec<&'static str> {
    entries
        .iter()
        .map(|e| match e.entry {
            Some(Entry::MessageReceived(_)) => "received",
            Some(Entry::MessageProcessed(_)) => "processed",
            Some(Entry::SideEffectExecuted(_)) => "effect",
            Some(Entry::PromiseCreated(_)) => "promise_created",
            Some(Entry::PromiseResolved(_)) => "promise_resolved",
            _ => "other",
        })
        .collect()
}

/// Checkpoint adapter that always captures `[7, 7, 7]` and records what it is asked to restore.
pub(super) struct FixedStateAdapter {
    pub restored: std::sync::Mutex<Vec<Vec<u8>>>,
}

impl FixedStateAdapter {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            restored: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl CheckpointStateAdapter for Arc<FixedStateAdapter> {
    async fn capture_state(&self) -> JournalResult<Option<Vec<u8>>> {
        Ok(Some(vec![7, 7, 7]))
    }

    async fn restore_state(&self, state_data: &[u8]) -> JournalResult<bool> {
        self.restored.lock().unwrap().push(state_data.to_vec());
        Ok(true)
    }
}

#[tokio::test]
async fn facet_reports_type_priority_and_config() {
    let storage = sqlite().await;
    let config = json!({"checkpoint_interval": 3});
    let facet = new_facet(&storage, config.clone());

    assert_eq!(facet.facet_type(), "durability");
    assert_eq!(facet.get_priority(), 50);
    assert_eq!(facet.get_config(), config);
}

#[tokio::test]
async fn attach_binds_actor_and_scope() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;

    let attached = facet.attached.as_ref().unwrap();
    assert_eq!(attached.actor_id, "actor-1");
    assert_eq!(attached.ctx.tenant_id, "tenant-a");
    assert_eq!(attached.ctx.namespace, "ns-a");
}

#[tokio::test]
async fn attach_rejects_invalid_config_and_stays_detached() {
    let storage = sqlite().await;
    for config in [
        json!({"checkpoint_interval": -1}),
        json!({"replay_on_activation": "yes"}),
        json!({"state_schema_version": 0}),
    ] {
        let mut facet = new_facet(&storage, config.clone());
        let err = facet.on_attach("actor-1", scope()).await.unwrap_err();
        assert!(
            matches!(err, plexspaces_facet::FacetError::InvalidConfig(_)),
            "{config}: {err}"
        );
        assert!(facet.attached.is_none());
    }
}

#[tokio::test]
async fn detach_releases_everything_bound_to_the_actor() {
    struct NoopHandler;
    #[async_trait::async_trait]
    impl ReplayHandler for NoopHandler {
        async fn replay_message(
            &self,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }
    }

    let storage = sqlite().await;
    let mut facet = attached(&storage, json!({})).await;
    facet.set_replay_handler(Box::new(NoopHandler)).await;
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;

    facet.on_detach("actor-1").await.unwrap();

    assert!(facet.attached.is_none());
    assert!(facet.replay_handler.get().is_none());
    assert!(facet.state_loader.get().is_none());
    assert!(facet.checkpoint_state_adapter.get().is_none());
}

#[tokio::test]
async fn detach_releases_state_even_when_flush_fails() {
    let storage = FaultyStorage::new(sqlite().await);
    let shared: Arc<dyn JournalStorage> = storage.clone();
    let mut facet = attached(&shared, json!({})).await;
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    storage
        .fail_flush
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let err = facet.on_detach("actor-1").await.unwrap_err();

    assert!(
        matches!(err, plexspaces_facet::FacetError::DetachmentFailed(_)),
        "{err}"
    );
    assert!(facet.attached.is_none());
    assert!(facet.checkpoint_state_adapter.get().is_none());
}

#[tokio::test]
async fn failed_recovery_leaves_the_facet_detached_and_reattachable() {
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
                state_schema_version: 9,
            },
        )
        .await
        .unwrap();
    let mut facet = new_facet(&storage, json!({}));

    let err = facet.on_attach("actor-1", scope()).await.unwrap_err();

    assert!(
        matches!(err, plexspaces_facet::FacetError::AttachmentFailed(_)),
        "{err}"
    );
    assert!(
        facet.attached.is_none(),
        "a failed recovery must not leave the facet attached"
    );

    // A facet that understands the schema attaches fine afterwards.
    let mut newer = new_facet(&storage, json!({"state_schema_version": 9}));
    newer.on_attach("actor-1", scope()).await.unwrap();
}

#[tokio::test]
async fn before_and_after_journal_a_message_in_order() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;
    let headers = HashMap::from([("k".to_string(), "v".to_string())]);

    facet
        .before_method("deposit", &[1, 2, 3, 4], &headers)
        .await
        .unwrap();
    facet
        .after_method("deposit", &[1, 2, 3, 4], &[9], &headers)
        .await
        .unwrap();

    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "processed"]);
    assert_eq!(
        entries.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [1, 2]
    );
    let Some(Entry::MessageReceived(received)) = &entries[0].entry else {
        panic!()
    };
    assert_eq!(received.message_type, "deposit");
    assert_eq!(received.payload, vec![1, 2, 3, 4]);
    assert_eq!(
        received.metadata, headers,
        "headers are journaled so replay can rebuild them"
    );
    let Some(Entry::MessageProcessed(processed)) = &entries[1].entry else {
        panic!()
    };
    assert_eq!(
        processed.result,
        ProcessingResult::ProcessingResultSuccess as i32
    );
    assert!(processed.error_message.is_empty());
    assert!(
        processed.response_payload.is_empty(),
        "facets never see a reply payload"
    );
}

#[tokio::test]
async fn on_error_journals_the_failure_and_propagates() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;
    facet
        .before_method("withdraw", &[], &HashMap::new())
        .await
        .unwrap();

    let handling = facet
        .on_error("withdraw", "insufficient funds")
        .await
        .unwrap();

    assert!(matches!(handling, ErrorHandling::Propagate));
    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "processed"]);
    let Some(Entry::MessageProcessed(processed)) = &entries[1].entry else {
        panic!()
    };
    assert_eq!(
        processed.result,
        ProcessingResult::ProcessingResultError as i32
    );
    assert_eq!(processed.error_message, "insufficient funds");
}

#[tokio::test]
async fn interception_without_attach_fails() {
    let storage = sqlite().await;
    let facet = new_facet(&storage, json!({}));

    let err = facet
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        plexspaces_facet::FacetError::InterceptionFailed(_)
    ));
    let err = facet.on_error("m", "e").await.unwrap_err();
    assert!(
        matches!(
            &err,
            plexspaces_facet::FacetError::InterceptionFailed(m)
                if m == "durability facet is not attached"
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn journal_failures_surface_as_interception_errors() {
    let storage = FaultyStorage::new(sqlite().await);
    let shared: Arc<dyn JournalStorage> = storage.clone();
    let facet = attached(&shared, json!({"replay_on_activation": false})).await;
    storage
        .fail_append
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let err = facet
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap_err();

    assert!(
        matches!(err, plexspaces_facet::FacetError::InterceptionFailed(_)),
        "{err}"
    );
}

#[tokio::test]
async fn checkpoints_follow_entries_since_the_last_checkpoint_not_multiples_of_the_interval() {
    let storage = sqlite().await;
    let mut facet = new_facet(
        &storage,
        json!({"replay_on_activation": false, "checkpoint_interval": 5}),
    );
    facet
        .set_checkpoint_state_adapter(Box::new(FixedStateAdapter::new()))
        .await;
    facet.on_attach("actor-1", scope()).await.unwrap();
    let headers = HashMap::new();

    // Journal sequences: m1 = 1..2, m2 (2 steps) = 3..6, m3 = 7..8, m4 (1 step) = 9..11.
    let recorder = facet.side_effect_recorder();
    let steps = |count: usize| {
        let recorder = Arc::clone(&recorder);
        async move {
            for _ in 0..count {
                recorder
                    .run(
                        "s",
                        SideEffectType::SideEffectTypeExternalCall,
                        Box::pin(async { Ok(vec![]) }),
                    )
                    .await
                    .unwrap();
            }
        }
    };
    for (method, step_count, expected_checkpoint) in [
        ("m1", 0, None),
        ("m2", 2, Some(6)),
        ("m3", 0, Some(6)),
        ("m4", 1, Some(11)),
    ] {
        facet.before_method(method, &[], &headers).await.unwrap();
        steps(step_count).await;
        facet
            .after_method(method, &[], &[], &headers)
            .await
            .unwrap();

        let latest = storage
            .get_latest_checkpoint(&ctx(), "actor-1")
            .await
            .ok()
            .map(|c| c.sequence);
        assert_eq!(latest, expected_checkpoint, "after {method}");
    }
    let stats = facet.attached.as_ref().unwrap().checkpoints.stats();
    assert_eq!(stats.checkpoints_created, 2);
}

#[tokio::test]
async fn metrics_series_carry_only_bounded_labels() {
    use ::metrics::{
        Counter, CounterFn, Gauge, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder,
        SharedString, Unit,
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct Seen(Mutex<Vec<(String, Vec<(String, String)>)>>);

    struct SeenRecorder(Arc<Seen>);

    struct Noop;
    impl CounterFn for Noop {
        fn increment(&self, _value: u64) {}
        fn absolute(&self, _value: u64) {}
    }
    impl HistogramFn for Noop {
        fn record(&self, _value: f64) {}
    }

    impl Recorder for SeenRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            self.note(key);
            Counter::from_arc(Arc::new(Noop))
        }
        fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
            self.note(key);
            Gauge::noop()
        }
        fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
            self.note(key);
            Histogram::from_arc(Arc::new(Noop))
        }
    }

    impl SeenRecorder {
        fn note(&self, key: &Key) {
            let labels = key
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            self.0
                 .0
                .lock()
                .unwrap()
                .push((key.name().to_string(), labels));
        }
    }

    let seen = Arc::new(Seen::default());
    let recorder = SeenRecorder(Arc::clone(&seen));
    // Handles are resolved once per attachment, so building them registers every series.
    let tenant_scope = crate::tenant_scope::TenantScope::from_attach_config(&scope());
    let _metrics = ::metrics::with_local_recorder(&recorder, || {
        metrics::DurabilityMetrics::new(&tenant_scope)
    });

    let series = seen.0.lock().unwrap();
    let journaling: Vec<_> = series
        .iter()
        .filter(|(name, _)| name.starts_with("plexspaces_journaling_"))
        .collect();
    assert!(!journaling.is_empty());
    for (name, labels) in journaling {
        let keys: Vec<&str> = labels.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            keys.contains(&"tenant_id") && keys.contains(&"namespace"),
            "{name}: {keys:?}"
        );
        assert!(
            keys.iter()
                .all(|k| ["tenant_id", "namespace", "phase", "outcome", "trigger"].contains(k)),
            "{name} has an unbounded label: {keys:?}"
        );
        assert!(
            !labels.iter().any(|(_, v)| v == "actor-1"),
            "{name} must not label by actor id"
        );
    }
}

#[tokio::test]
async fn exit_without_adapter_state_writes_no_checkpoint() {
    let storage = sqlite().await;
    let mut facet = attached(&storage, json!({"replay_on_activation": false})).await;
    process(&facet, "m").await;

    facet
        .on_exit("actor-1", "peer", &ExitReason::Normal)
        .await
        .unwrap();

    assert!(matches!(
        storage.get_latest_checkpoint(&ctx(), "actor-1").await,
        Err(plexspaces_service_traits::JournalError::CheckpointNotFound(id)) if id == "actor-1"
    ));
}
