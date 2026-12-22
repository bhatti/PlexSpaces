// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// End-to-end tests of how the durability journal closes a message that a later facet's
// `before_method` rejects or short-circuits: with a real actor, `MessageReceived` is always
// followed by a `MessageProcessed`, so recovery never replays a message that never ran.

#[cfg(feature = "sqlite-backend")]
mod facet_interceptor_journal_tests {
    use async_trait::async_trait;
    use plexspaces_actor::ActorInstance;
    use plexspaces_actor::{Actor, ActorContext, ActorId, BehaviorError, BehaviorType, Message};
    use plexspaces_channel::mailbox::{mailbox_config_default, Mailbox};
    use plexspaces_common::{RequestContext, RequestContextExt};
    use plexspaces_facet::{ErrorHandling, Facet, FacetError, InterceptResult};
    use plexspaces_journaling::sql::SqliteJournalStorage;
    use plexspaces_journaling::{DurabilityFacet, Entry, JournalStorage, ProcessingResult};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    const TENANT: &str = "tenant-a";
    const NAMESPACE: &str = "interceptor-ns";

    /// Adds 1 per `add`; a message another facet should have kept away (`guarded`) adds 100.
    struct TallyActor {
        total: u64,
        observed: Arc<AtomicU64>,
    }

    #[async_trait]
    impl Actor for TallyActor {
        async fn handle_message(
            &mut self,
            _ctx: &ActorContext,
            msg: Message,
        ) -> Result<(), BehaviorError> {
            self.total += if msg.message_type == "add" { 1 } else { 100 };
            self.observed.store(self.total, Ordering::SeqCst);
            Ok(())
        }

        fn behavior_type(&self) -> BehaviorType {
            BehaviorType::Custom("tally".to_string())
        }
    }

    /// Runs after durability in `before_method` (lower priority runs later): rejects
    /// `reject_me` and short-circuits `short_me`.
    struct Gate;

    #[async_trait]
    impl Facet for Gate {
        fn facet_type(&self) -> &str {
            "gate"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
            Ok(())
        }
        async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
            Ok(())
        }
        async fn before_method(
            &self,
            method: &str,
            _args: &[u8],
            _headers: &HashMap<String, String>,
        ) -> Result<InterceptResult, FacetError> {
            match method {
                "reject_me" => Err(FacetError::InterceptionFailed("rejected".to_string())),
                "short_me" => Ok(InterceptResult::ShortCircuit(b"cached".to_vec())),
                _ => Ok(InterceptResult::Continue),
            }
        }
        fn get_config(&self) -> Value {
            serde_json::json!({})
        }
        fn get_priority(&self) -> i32 {
            10
        }
    }

    /// Highest priority: its `after_method` and `on_error` run last, so its signal proves the
    /// durability facet already finished its journal write.
    struct DoneSignal(mpsc::UnboundedSender<()>);

    #[async_trait]
    impl Facet for DoneSignal {
        fn facet_type(&self) -> &str {
            "done-signal"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
            Ok(())
        }
        async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
            Ok(())
        }
        async fn after_method(
            &self,
            _method: &str,
            _args: &[u8],
            _result: &[u8],
            _headers: &HashMap<String, String>,
        ) -> Result<InterceptResult, FacetError> {
            self.0.send(()).ok();
            Ok(InterceptResult::Continue)
        }
        async fn on_error(&self, _method: &str, _error: &str) -> Result<ErrorHandling, FacetError> {
            self.0.send(()).ok();
            Ok(ErrorHandling::Propagate)
        }
        fn get_config(&self) -> Value {
            serde_json::json!({})
        }
        fn get_priority(&self) -> i32 {
            100
        }
    }

    fn actor_id() -> ActorId {
        ActorId::new("tally", "tally", NAMESPACE, "test-node").expect("valid actor id")
    }

    async fn actor(observed: Arc<AtomicU64>) -> ActorInstance {
        let id = actor_id();
        let locator =
            plexspaces_node::service_locator_helpers::create_default_service_locator(None, None)
                .await
                .expect("default service locator");
        let service_locator: Arc<dyn plexspaces_actor::ServiceLocator> = locator;
        let self_ref =
            plexspaces_service_traits::SpawnedActorRef::new(id.clone()).expect("self ref");
        let context = Arc::new(
            ActorContext::new(
                id.node_id().to_string(),
                TENANT.to_string(),
                NAMESPACE.to_string(),
                service_locator,
                None,
            )
            .with_self_ref(self_ref),
        );
        let mailbox = Mailbox::new(
            mailbox_config_default(),
            id.to_string(),
            String::new(),
            String::new(),
            None,
            None,
        )
        .await
        .unwrap();
        ActorInstance::new(
            id,
            Box::new(TallyActor { total: 0, observed }),
            mailbox,
            std::sync::Arc::unwrap_or_clone(context),
        )
    }

    async fn start(
        actor: &mut ActorInstance,
        storage: &Arc<dyn JournalStorage>,
    ) -> mpsc::UnboundedReceiver<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        actor
            .attach_facet(Box::new(DurabilityFacet::new(
                Arc::clone(storage),
                serde_json::json!({}),
                50,
            )))
            .await
            .unwrap();
        actor.attach_facet(Box::new(Gate)).await.unwrap();
        actor.attach_facet(Box::new(DoneSignal(tx))).await.unwrap();
        actor.start().await.unwrap();
        rx
    }

    async fn send(actor: &ActorInstance, message_type: &str) {
        let message = Message {
            id: ulid::Ulid::new().to_string(),
            message_type: message_type.to_string(),
            receiver_id: actor_id().to_string(),
            ..Default::default()
        };
        actor.send(message).await.unwrap();
    }

    async fn storage() -> Arc<dyn JournalStorage> {
        Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
    }

    /// Journaled `(received message type | processed result)` pairs, in order.
    async fn outcomes(storage: &Arc<dyn JournalStorage>) -> Vec<String> {
        let ctx = RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());
        storage
            .replay_from(&ctx, &actor_id().to_string(), 0)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.entry {
                Some(Entry::MessageReceived(received)) => {
                    Some(format!("received:{}", received.message_type))
                }
                Some(Entry::MessageProcessed(processed)) => Some(format!(
                    "processed:{}",
                    ProcessingResult::try_from(processed.result)
                        .unwrap()
                        .as_str_name()
                )),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_message_rejected_by_a_later_facet_is_journaled_as_failed_and_not_replayed() {
        let storage = storage().await;
        let observed = Arc::new(AtomicU64::new(0));
        let mut first = actor(Arc::clone(&observed)).await;
        let mut done = start(&mut first, &storage).await;
        for message_type in ["add", "reject_me", "add"] {
            send(&first, message_type).await;
        }
        for _ in 0..3 {
            done.recv().await.unwrap();
        }
        assert_eq!(
            observed.load(Ordering::SeqCst),
            2,
            "the rejected message never reached the handler"
        );
        assert_eq!(
            outcomes(&storage).await,
            [
                "received:add",
                "processed:PROCESSING_RESULT_SUCCESS",
                "received:reject_me",
                "processed:PROCESSING_RESULT_ERROR",
                "received:add",
                "processed:PROCESSING_RESULT_SUCCESS",
            ]
        );
        first.stop().await.unwrap();

        observed.store(0, Ordering::SeqCst);
        let mut second = actor(Arc::clone(&observed)).await;
        let _done = start(&mut second, &storage).await;
        assert_eq!(
            observed.load(Ordering::SeqCst),
            2,
            "recovery did not replay the rejected message"
        );
    }

    #[tokio::test]
    async fn a_short_circuited_message_is_journaled_as_failed_and_not_replayed() {
        let storage = storage().await;
        let observed = Arc::new(AtomicU64::new(0));
        let mut first = actor(Arc::clone(&observed)).await;
        let mut done = start(&mut first, &storage).await;
        for message_type in ["add", "short_me", "add"] {
            send(&first, message_type).await;
        }
        for _ in 0..3 {
            done.recv().await.unwrap();
        }

        assert_eq!(
            observed.load(Ordering::SeqCst),
            2,
            "the handler did not run for the short-circuited message"
        );
        assert_eq!(
            outcomes(&storage).await,
            [
                "received:add",
                "processed:PROCESSING_RESULT_SUCCESS",
                "received:short_me",
                "processed:PROCESSING_RESULT_ERROR",
                "received:add",
                "processed:PROCESSING_RESULT_SUCCESS",
            ]
        );
        first.stop().await.unwrap();

        // Replaying the short-circuited message would run the handler's `100` branch.
        observed.store(0, Ordering::SeqCst);
        let mut second = actor(Arc::clone(&observed)).await;
        let _done = start(&mut second, &storage).await;
        assert_eq!(
            observed.load(Ordering::SeqCst),
            2,
            "recovery did not replay the short-circuited message"
        );
    }
}
