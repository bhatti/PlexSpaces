// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Integration tests for `ctx.run` side effects: journaled once, served from the journal when
// the actor restarts and its messages are replayed.

#[cfg(feature = "sqlite-backend")]
mod sqlite_tests {
    use crate::suite::test_ctx;
    use plexspaces_facet::Facet;
    use plexspaces_journaling::sql::SqliteJournalStorage;
    use plexspaces_journaling::*;
    use plexspaces_proto::common::v1::Message;
    use plexspaces_service_traits::{SideEffectOp, SideEffectRecorder};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    const CALL: SideEffectType = SideEffectType::SideEffectTypeExternalCall;
    const ACTOR: &str = "side-effect-actor";

    async fn storage() -> Arc<dyn JournalStorage> {
        Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
    }

    fn effect(runs: &Arc<AtomicU32>, value: &'static str) -> SideEffectOp<'static> {
        let runs = Arc::clone(runs);
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(value.as_bytes().to_vec())
        })
    }

    /// Replays every journaled message by running the same two steps the original handler ran.
    struct PriceHandler {
        recorder: Arc<dyn SideEffectRecorder>,
        runs: Arc<AtomicU32>,
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[async_trait::async_trait]
    impl ReplayHandler for PriceHandler {
        async fn replay_message(
            &self,
            _message: Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let quote = self
                .recorder
                .run("quote", CALL, effect(&self.runs, "live-quote"))
                .await?;
            let tax = self
                .recorder
                .run("tax", CALL, effect(&self.runs, "live-tax"))
                .await?;
            self.seen.lock().unwrap().push((
                String::from_utf8(quote).unwrap(),
                String::from_utf8(tax).unwrap(),
            ));
            Ok(())
        }
    }

    /// Runs a message with two steps through a live facet.
    async fn run_message(facet: &DurabilityFacet, quote: &'static str, tax: &'static str) {
        let recorder = facet.side_effect_recorder();
        let runs = Arc::new(AtomicU32::new(0));
        let headers = HashMap::new();
        facet
            .before_method("price", b"order", &headers)
            .await
            .unwrap();
        recorder
            .run("quote", CALL, effect(&runs, quote))
            .await
            .unwrap();
        recorder.run("tax", CALL, effect(&runs, tax)).await.unwrap();
        facet
            .after_method("price", b"order", &[], &headers)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn steps_are_journaled_between_the_message_entries() {
        let storage = storage().await;
        let mut facet = DurabilityFacet::new(
            storage.clone(),
            serde_json::json!({"replay_on_activation": false}),
            50,
        );
        facet
            .on_attach(ACTOR, crate::suite::attach_config())
            .await
            .unwrap();

        run_message(&facet, "q1", "t1").await;

        let entries = storage.replay_from(&test_ctx(), ACTOR, 0).await.unwrap();
        let kinds: Vec<_> = entries
            .iter()
            .map(|e| match &e.entry {
                Some(Entry::MessageReceived(_)) => "received",
                Some(Entry::SideEffectExecuted(_)) => "effect",
                Some(Entry::MessageProcessed(_)) => "processed",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["received", "effect", "effect", "processed"]);
    }

    #[tokio::test]
    async fn restart_replays_messages_with_their_journaled_results() {
        let storage = storage().await;
        let mut first = DurabilityFacet::new(
            storage.clone(),
            serde_json::json!({"replay_on_activation": false}),
            50,
        );
        first
            .on_attach(ACTOR, crate::suite::attach_config())
            .await
            .unwrap();
        run_message(&first, "q1", "t1").await;
        run_message(&first, "q2", "t2").await;
        first.on_detach(ACTOR).await.unwrap();

        let mut second = DurabilityFacet::new(storage.clone(), serde_json::json!({}), 50);
        let (runs, seen) = (
            Arc::new(AtomicU32::new(0)),
            Arc::new(Mutex::new(Vec::new())),
        );
        let handler = PriceHandler {
            recorder: second.side_effect_recorder(),
            runs: Arc::clone(&runs),
            seen: Arc::clone(&seen),
        };
        second.set_replay_handler(Box::new(handler)).await;
        second
            .on_attach(ACTOR, crate::suite::attach_config())
            .await
            .unwrap();

        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "no effect runs again on replay"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("q1".to_string(), "t1".to_string()),
                ("q2".to_string(), "t2".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn a_reused_step_name_keeps_each_messages_own_result() {
        let storage = storage().await;
        let mut first = DurabilityFacet::new(
            storage.clone(),
            serde_json::json!({"replay_on_activation": false}),
            50,
        );
        first
            .on_attach(ACTOR, crate::suite::attach_config())
            .await
            .unwrap();
        for i in 0..20 {
            let (quote, tax) = (
                Box::leak(format!("q{i}").into_boxed_str()),
                Box::leak(format!("t{i}").into_boxed_str()),
            );
            run_message(&first, quote, tax).await;
        }
        first.on_detach(ACTOR).await.unwrap();

        let mut second = DurabilityFacet::new(storage, serde_json::json!({}), 50);
        let (runs, seen) = (
            Arc::new(AtomicU32::new(0)),
            Arc::new(Mutex::new(Vec::new())),
        );
        let handler = PriceHandler {
            recorder: second.side_effect_recorder(),
            runs: Arc::clone(&runs),
            seen: Arc::clone(&seen),
        };
        second.set_replay_handler(Box::new(handler)).await;
        second
            .on_attach(ACTOR, crate::suite::attach_config())
            .await
            .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 20);
        for (i, (quote, tax)) in seen.iter().enumerate() {
            assert_eq!(
                (quote.as_str(), tax.as_str()),
                (format!("q{i}").as_str(), format!("t{i}").as_str())
            );
        }
    }
}
