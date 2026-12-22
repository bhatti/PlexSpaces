// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// End-to-end tests of `ActorContext::run` and failed-message recovery with a real actor and
// the durability facet: handlers use `ctx.run`, the actor restarts, and replay serves the
// journaled results without running the effects again.

#[cfg(feature = "sqlite-backend")]
mod ctx_run_tests {
    use async_trait::async_trait;
    use plexspaces_actor::ActorInstance;
    use plexspaces_actor::{Actor, ActorContext, ActorId, BehaviorError, BehaviorType, Message};
    use plexspaces_channel::mailbox::{mailbox_config_default, Mailbox};
    use plexspaces_facet::{ErrorHandling, Facet, FacetError, InterceptResult};
    use plexspaces_journaling::sql::SqliteJournalStorage;
    use plexspaces_journaling::{DurabilityFacet, JournalStorage, SideEffectType};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    const NAMESPACE: &str = "ctx-run-ns";

    /// Counters shared across actor lives so the test can observe what ran.
    #[derive(Clone, Default)]
    struct Observed {
        /// Times the external call actually executed.
        effect_runs: Arc<AtomicU32>,
        /// The actor's total, updated whenever a message is handled (live or replayed).
        total: Arc<AtomicU64>,
    }

    /// Adds the price returned by an external "quote" call to its total.
    struct BuyerActor {
        total: u64,
        observed: Observed,
    }

    #[async_trait]
    impl Actor for BuyerActor {
        async fn handle_message(
            &mut self,
            ctx: &ActorContext,
            msg: Message,
        ) -> Result<(), BehaviorError> {
            match msg.message_type.as_str() {
                "buy" => {
                    let runs = Arc::clone(&self.observed.effect_runs);
                    let quote = ctx
                        .run(
                            "quote",
                            SideEffectType::SideEffectTypeExternalCall,
                            || async move {
                                runs.fetch_add(1, Ordering::SeqCst);
                                Ok::<_, std::io::Error>(b"5".to_vec())
                            },
                        )
                        .await
                        .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
                    self.total += String::from_utf8(quote).unwrap().parse::<u64>().unwrap();
                    self.observed.total.store(self.total, Ordering::SeqCst);
                    Ok(())
                }
                _ => Err(BehaviorError::ProcessingError("rejected".to_string())),
            }
        }

        fn behavior_type(&self) -> BehaviorType {
            BehaviorType::Custom("buyer".to_string())
        }
    }

    /// Runs after durability on every message (highest priority runs its `after_method` and
    /// `on_error` last), so receiving its signal proves the journal write finished.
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
        ActorId::new("buyer", "buyer", NAMESPACE, "test-node").expect("valid actor id")
    }

    /// Builds the actor the way the other actor integration tests do: a real service locator
    /// and a context whose self reference is set.
    async fn actor(observed: Observed) -> ActorInstance {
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
                "tenant-a".to_string(),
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
            Box::new(BuyerActor { total: 0, observed }),
            mailbox,
            std::sync::Arc::unwrap_or_clone(context),
        )
    }

    async fn start_with_durability(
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

    #[tokio::test]
    async fn restart_replays_handlers_with_journaled_effect_results() {
        let storage = storage().await;
        let observed = Observed::default();
        let mut first = actor(observed.clone()).await;
        let mut done = start_with_durability(&mut first, &storage).await;
        for _ in 0..3 {
            send(&first, "buy").await;
        }
        for _ in 0..3 {
            done.recv().await.unwrap();
        }
        assert_eq!(observed.effect_runs.load(Ordering::SeqCst), 3);
        assert_eq!(observed.total.load(Ordering::SeqCst), 15);
        first.stop().await.unwrap();

        observed.total.store(0, Ordering::SeqCst);
        let mut second = actor(observed.clone()).await;
        let _done = start_with_durability(&mut second, &storage).await;

        assert_eq!(
            observed.total.load(Ordering::SeqCst),
            15,
            "state rebuilt by replay"
        );
        assert_eq!(
            observed.effect_runs.load(Ordering::SeqCst),
            3,
            "replay served the journaled quotes instead of calling out again"
        );
    }

    #[tokio::test]
    async fn a_message_whose_handler_failed_does_not_break_the_next_activation() {
        let storage = storage().await;
        let observed = Observed::default();
        let mut first = actor(observed.clone()).await;
        let mut done = start_with_durability(&mut first, &storage).await;
        for message_type in ["buy", "poison", "buy"] {
            send(&first, message_type).await;
        }
        for _ in 0..3 {
            done.recv().await.unwrap();
        }
        assert_eq!(observed.total.load(Ordering::SeqCst), 10);
        first.stop().await.unwrap();

        observed.total.store(0, Ordering::SeqCst);
        let mut second = actor(observed.clone()).await;
        let _done = start_with_durability(&mut second, &storage).await;

        assert_eq!(
            observed.total.load(Ordering::SeqCst),
            10,
            "recovery skipped the failed message"
        );
    }
}
