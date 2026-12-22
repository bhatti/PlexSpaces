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

//! An actor spawned through `ActorBuilder::spawn` that ends on its own is unregistered by the
//! registry's termination watcher, like actors spawned through the factory.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_actor::{
    Actor, ActorBuilder, ActorContext, BehaviorError, BehaviorType, Message, RequestContext,
    RequestContextExt, ServiceLocator,
};
use plexspaces_proto::actor_lifecycle_event::EventType;

struct Idle;

#[async_trait]
impl Actor for Idle {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

#[tokio::test]
async fn a_builder_spawned_actor_that_stops_on_its_own_is_unregistered() {
    let locator: Arc<dyn ServiceLocator> =
        plexspaces_node::create_default_service_locator(None, None).await.expect("default service locator");
    let registry = locator.actor_registry().await.expect("registry");
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let mut events = registry.subscribe_lifecycle_events(&ctx).unwrap().events;

    let actor_ref = ActorBuilder::new(Box::new(Idle))
        .with_name("ends-on-its-own")
        .spawn(&ctx, Arc::clone(&locator))
        .await
        .expect("spawn");
    let id = actor_ref.id().clone();
    assert!(registry.lookup_actor(&ctx, &id).await.is_some());

    // Ending the actor through its state handle is not a stop that cleans up after itself.
    registry
        .get_actor_instance(&ctx, &id)
        .await
        .expect("local instance")
        .stop_actor()
        .await
        .expect("stop");
    let terminated = async {
        loop {
            let event = events.recv().await.expect("lifecycle event");
            if event.actor_id == id.to_string()
                && matches!(event.event_type, Some(EventType::Terminated(_)))
            {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), terminated)
        .await
        .expect("the watcher announces the termination");

    // The event is published after the cleanup, so the actor is already gone.
    assert!(registry.lookup_actor(&ctx, &id).await.is_none());
}
