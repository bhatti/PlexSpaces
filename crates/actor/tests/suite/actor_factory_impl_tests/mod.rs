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

//! Comprehensive tests for ActorFactoryImpl, split by concern (helpers live here)
//!
//! Tests all methods to ensure 95%+ coverage:
//! - activate_virtual_actor: success, already active, not virtual, not found, error paths
//! - spawn_actor: success, with config, with labels, error paths
//! - spawn_built_actor: regular actor, virtual actor eager, virtual actor lazy, error paths
//! - watch_actor_termination: normal, panic, cancelled, unknown error
//! - normalize_actor_id: with @ format, without @ format, different node ID

use async_trait::async_trait;
use plexspaces_actor::Message;
use plexspaces_actor::{
    actor_factory_impl::ActorFactoryImpl, ActorBuilder, ActorFactory, ActorRef,
};
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, ActorRegistrationParams, ActorRegistry,
    BehaviorError, BehaviorType, RequestContext, RequestContextExt, VirtualActorManager,
};
use plexspaces_journaling::VirtualActorFacet;
use std::collections::HashMap;
use std::sync::Arc;

pub(super) fn make_spawn_spec(
    actor_id: &ActorId,
    actor_type: &str,
    config: Option<plexspaces_proto::v1::actor::ActorConfig>,
    labels: HashMap<String, String>,
) -> plexspaces_proto::actor::v1::ActorSpawnSpec {
    use plexspaces_proto::common::v1::ActorIdentity;
    plexspaces_actor::ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: actor_id.name().to_string(),
            actor_type: actor_type.to_string(),
        }),
        namespace: actor_id.namespace().to_string(),
        config,
        labels,
        ..Default::default()
    }
}

pub(super) fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", "default", "test-node").expect("valid test actor id")
}

/// Request scope of the tenant and namespace the activation tests register their actors in.
pub(super) fn default_ctx() -> RequestContext {
    RequestContext::new_without_auth("default".to_string(), "default".to_string())
}

/// Test behavior for actor factory tests
pub(super) struct TestBehavior {
    received: Arc<tokio::sync::Mutex<Vec<Message>>>,
}

impl TestBehavior {
    pub(super) fn new() -> Self {
        Self {
            received: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl ActorTrait for TestBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.received.lock().await.push(msg);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

pub(super) struct InitReadsActorIdBehavior {
    observed_ids: Arc<tokio::sync::Mutex<Vec<ActorId>>>,
}

#[async_trait]
impl ActorTrait for InitReadsActorIdBehavior {
    async fn init(&mut self, ctx: &ActorContext) -> Result<(), plexspaces_actor::ActorError> {
        self.observed_ids.lock().await.push(ctx.actor_id().clone());
        Ok(())
    }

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

/// Helper to create a test ServiceLocator with all required services
pub(super) async fn create_test_service_locator() -> Arc<dyn plexspaces_actor::ServiceLocator> {
    use plexspaces_actor::{Actor as ActorTrait2, ServiceLocator};
    use plexspaces_node::create_default_service_locator;
    let sl = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let registry = sl.get_behavior_registry().await.unwrap();
    for scope in fixture_scopes() {
        for class in ["test-type", "test", "gen_server"] {
            registry
                .register(&scope, "test", class, |_scope, _args| {
                    Box::pin(
                        async move { Ok(Box::new(TestBehavior::new()) as Box<dyn ActorTrait2>) },
                    )
                })
                .await
                .unwrap();
        }
    }
    sl as Arc<dyn plexspaces_actor::ServiceLocator>
}

/// The tenants and namespaces the tests of this suite spawn in. The behavior registry is keyed
/// by scope, so each fixture class is registered in every one of them.
pub(super) fn fixture_scopes() -> Vec<RequestContext> {
    let mut scopes = Vec::new();
    for tenant in [
        "internal",
        "tenant-a",
        "tenant-b",
        "acme",
        "default",
        "test-tenant",
    ] {
        for namespace in [
            "system",
            "default",
            "caller-ns",
            "actor-ns",
            "test-namespace",
            "ns",
        ] {
            scopes.push(RequestContext::new_without_auth(
                tenant.to_string(),
                namespace.to_string(),
            ));
        }
    }
    scopes
}

// Note: test_spawn_built_actor_downcast_error removed - no longer needed since
// spawn_built_actor now takes Arc<Actor> directly, so type errors are caught at compile time

// Note: watch_actor_termination is a private method
// It is tested indirectly through spawn_built_actor which calls it
// This is acceptable for 95%+ coverage as it's an implementation detail

// Note: normalize_actor_id and setup_facets are private methods
// They are tested indirectly through public methods (spawn_actor, activate_virtual_actor)
// This is acceptable for 95%+ coverage as they're implementation details

mod activation;
mod built_actor;
mod durable;
mod spawn;
