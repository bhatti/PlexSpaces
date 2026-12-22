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

//! Shared helpers for virtual actor manager tests.

use std::sync::Arc;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;

use crate::virtual_actor_lifecycle_facet::VirtualActorLifecycleFacet;
use crate::virtual_actor_manager::VirtualActorManager;
use crate::{ActorId, ActorRegistry, RequestContext, RequestContextExt};

/// Tenant every test registration belongs to.
pub(super) const TEST_TENANT: &str = "test-tenant";

/// Request scope of an arbitrary tenant in the test namespace.
pub(super) fn scope(tenant: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), "namespace".to_string())
}

/// Request scope of [`TEST_TENANT`].
pub(super) fn test_ctx() -> RequestContext {
    RequestContext::new_without_auth(TEST_TENANT.to_string(), "namespace".to_string())
}

pub(super) async fn create_test_manager() -> VirtualActorManager {
    create_test_manager_with_clock().await.0
}

/// A manager together with the manual clock it reads, for tests that move time.
pub(super) async fn create_test_manager_with_clock(
) -> (VirtualActorManager, Arc<plexspaces_common::ManualClock>) {
    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let clock = Arc::new(plexspaces_common::ManualClock::new());
    (
        VirtualActorManager::new(actor_registry, clock.clone()),
        clock,
    )
}

/// Build a minimal ActorSpawnSpec for testing.
pub(super) fn test_spec(actor_type: &str, namespace: &str, tenant_id: &str) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: actor_type.to_string(),
            actor_type: actor_type.to_string(),
        }),
        namespace: namespace.to_string(),
        tenant_id: tenant_id.to_string(),
        ..Default::default()
    }
}

/// Minimal mock lifecycle facet for unit tests (no dependency on plexspaces_journaling)
#[derive(Debug)]
pub(super) struct MockLifecycleFacet;

#[async_trait::async_trait]
impl VirtualActorLifecycleFacet for MockLifecycleFacet {
    async fn get_activation_strategy(&self) -> plexspaces_common::ActivationStrategy {
        plexspaces_common::ActivationStrategy::ActivationStrategyLazy
    }
    async fn get_lifecycle_state(&self) -> crate::VirtualActorLifecycleState {
        crate::VirtualActorLifecycleState {
            last_activated: None,
            activation_count: 0,
            idle_timeout: std::time::Duration::from_secs(300),
        }
    }
    async fn should_activate(&self) -> bool {
        false
    }
    async fn mark_activated(&self) {}
    async fn mark_deactivated(&self) {}
}

/// Mock lifecycle facet with a chosen activation strategy and idle timeout, for the idle check.
#[derive(Debug)]
pub(super) struct TimedLifecycleFacet {
    pub(super) strategy: plexspaces_common::ActivationStrategy,
    pub(super) idle_timeout: std::time::Duration,
}

#[async_trait::async_trait]
impl VirtualActorLifecycleFacet for TimedLifecycleFacet {
    async fn get_activation_strategy(&self) -> plexspaces_common::ActivationStrategy {
        self.strategy.clone()
    }
    async fn get_lifecycle_state(&self) -> crate::VirtualActorLifecycleState {
        crate::VirtualActorLifecycleState {
            last_activated: None,
            activation_count: 0,
            idle_timeout: self.idle_timeout,
        }
    }
    async fn should_activate(&self) -> bool {
        false
    }
    async fn mark_activated(&self) {}
    async fn mark_deactivated(&self) {}
}

/// Helper to create a test VirtualActorFacet (uses inline mock to avoid crate version conflicts)
pub(super) fn create_test_virtual_actor_facet(
) -> Arc<tokio::sync::RwLock<Box<dyn VirtualActorLifecycleFacet>>> {
    Arc::new(tokio::sync::RwLock::new(
        Box::new(MockLifecycleFacet) as Box<dyn VirtualActorLifecycleFacet>
    ))
}

pub(super) fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", "namespace", "node-1").unwrap()
}
