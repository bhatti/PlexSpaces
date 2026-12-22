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

//! Facet attach, list and detach tests, the order of facet and behavior hooks, and the
//! durability wiring (recorder, mailbox flush).

use plexspaces_facet::FacetError;
use tokio::sync::mpsc;

use super::common::*;

/// Behavior that reports its lifecycle hooks into the same channel as the probe facets, so the
/// test sees one interleaved order.
struct OrderedBehavior {
    events: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl crate::Actor for OrderedBehavior {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        let _ = self.events.send("behavior:init".to_string());
        Ok(())
    }

    async fn on_facets_ready(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        let _ = self.events.send("behavior:on_facets_ready".to_string());
        Ok(())
    }

    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    async fn on_facets_detaching(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), ActorError> {
        let _ = self.events.send("behavior:on_facets_detaching".to_string());
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), ActorError> {
        let _ = self.events.send("behavior:terminate".to_string());
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Everything reported so far, in order.
fn drain(events: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event);
    }
    seen
}

#[tokio::test]
async fn test_attach_facet() {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let actor = new_actor("test-actor", Box::new(MockBehavior::new())).await;

    let facet_type = actor
        .attach_facet(Box::new(ProbeFacet::new("test-facet", 50, events_tx)))
        .await
        .unwrap();

    assert_eq!(facet_type, "test-facet");
    assert_eq!(actor.list_facets().await, vec!["test-facet".to_string()]);
    assert!(actor.get_facet("test-facet").await.is_some());
    assert_eq!(drain(&mut events), vec!["test-facet:on_attach".to_string()]);
}

#[tokio::test]
async fn test_list_facets() {
    let actor = new_actor("test-actor", Box::new(MockBehavior::new())).await;

    assert!(actor.list_facets().await.is_empty());
}

#[tokio::test]
async fn test_detach_facet() {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let actor = new_actor("test-actor", Box::new(MockBehavior::new())).await;
    actor
        .attach_facet(Box::new(ProbeFacet::new("test-facet", 50, events_tx)))
        .await
        .unwrap();

    actor.detach_facet("test-facet").await.unwrap();

    assert!(actor.list_facets().await.is_empty());
    assert_eq!(
        drain(&mut events),
        vec![
            "test-facet:on_attach".to_string(),
            "test-facet:on_detach".to_string()
        ]
    );
}

#[tokio::test]
async fn detaching_a_facet_that_is_not_attached_is_a_facet_error() {
    let actor = new_actor("test-actor", Box::new(MockBehavior::new())).await;

    let result = actor.detach_facet("non-existent").await;

    assert!(
        matches!(result, Err(ActorError::FacetError(FacetError::NotFound(name))) if name.contains("non-existent"))
    );
}

#[tokio::test]
async fn facet_and_behavior_hooks_run_in_the_documented_order() {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let behavior = OrderedBehavior {
        events: events_tx.clone(),
    };
    let mut actor = new_actor("ordered", Box::new(behavior)).await;
    // Attached low priority first: attach order must not decide the hook order.
    actor
        .attach_facet(Box::new(ProbeFacet::new("low", 10, events_tx.clone())))
        .await
        .unwrap();
    actor
        .attach_facet(Box::new(ProbeFacet::new("high", 100, events_tx)))
        .await
        .unwrap();

    actor.start().await.unwrap();
    actor.stop().await.unwrap();

    let expected: Vec<String> = [
        "low:on_attach",
        "high:on_attach",
        "behavior:init",
        "high:on_init_complete",
        "low:on_init_complete",
        "behavior:on_facets_ready",
        "high:on_terminate_start",
        "low:on_terminate_start",
        "behavior:on_facets_detaching",
        "behavior:terminate",
        "low:on_detach",
        "high:on_detach",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(drain(&mut events), expected);
}

#[tokio::test]
async fn attaching_durability_installs_the_recorder_and_detaching_clears_it() {
    let actor = new_actor("durable", Box::new(MockBehavior::new())).await;
    assert!(actor.context().side_effect_recorder().is_none());

    actor.attach_facet(durability_facet().await).await.unwrap();
    assert!(actor.context().side_effect_recorder().is_some());

    actor.detach_facet("durability").await.unwrap();
    assert!(actor.context().side_effect_recorder().is_none());
    assert!(actor.list_facets().await.is_empty());
}

#[tokio::test]
async fn a_failed_second_durability_attach_keeps_the_first_recorder() {
    let actor = new_actor("durable-twice", Box::new(MockBehavior::new())).await;
    actor.attach_facet(durability_facet().await).await.unwrap();
    let first = actor
        .context()
        .side_effect_recorder()
        .expect("recorder of the first facet");

    let second = actor.attach_facet(durability_facet().await).await;

    assert!(matches!(second, Err(ActorError::FacetError(_))));
    let current = actor
        .context()
        .side_effect_recorder()
        .expect("recorder still installed");
    assert!(
        Arc::ptr_eq(&first, &current),
        "the failed attach must not replace the first facet's recorder"
    );
}

#[tokio::test]
async fn detaching_durability_flushes_a_durable_mailbox() {
    let id = runtime_actor_id("durable-mailbox");
    let actor = actor_with_mailbox(
        "durable-mailbox",
        Box::new(MockBehavior::new()),
        durable_mailbox(&id).await,
    )
    .await;
    actor.attach_facet(durability_facet().await).await.unwrap();
    actor
        .send(create_test_message(b"before".to_vec()))
        .await
        .unwrap();

    actor.detach_facet("durability").await.unwrap();

    let refused = actor.send(create_test_message(b"after".to_vec())).await;
    assert!(
        matches!(refused, Err(ActorError::MailboxError(_))),
        "a flushed mailbox accepts nothing more"
    );
}
