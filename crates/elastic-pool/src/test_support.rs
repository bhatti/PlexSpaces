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

//! Fakes shared by the unit tests of the pool and the registry.

use crate::WorkerHost;
use plexspaces_common::RequestContext;
use plexspaces_service_traits::{ActorFactory, ActorId};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A factory that "spawns" actors by numbering them and records what was stopped.
#[derive(Default)]
pub(crate) struct FakeFactory {
    pub(crate) next: std::sync::atomic::AtomicU32,
    pub(crate) stopped: std::sync::Mutex<Vec<String>>,
    pub(crate) fail_spawn: AtomicBool,
}

struct FakeWorker(String);

#[async_trait::async_trait]
impl plexspaces_service_traits::MessageSender for FakeWorker {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        _message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    fn actor_id(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl ActorFactory for FakeFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_service_traits::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        if self.fail_spawn.load(Ordering::SeqCst) {
            return Err("spawn refused".into());
        }
        self.next.fetch_add(1, Ordering::SeqCst);
        let identity = spec.identity.as_ref().unwrap();
        assert_eq!(identity.actor_type, "Worker");
        use plexspaces_common::RequestContextExt as _;
        assert_eq!(spec.tenant_id, ctx.tenant_id());
        let id = ActorId::from_actor_identity(identity, spec.namespace.clone(), "node1").unwrap();
        Ok(Arc::new(FakeWorker(id.as_str().to_string())))
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.stopped
            .lock()
            .unwrap()
            .push(actor_id.as_str().to_string());
        Ok(())
    }
}

pub(crate) fn test_host() -> WorkerHost {
    test_host_with_factory().0
}

pub(crate) fn test_host_with_factory() -> (WorkerHost, Arc<FakeFactory>) {
    let factory = Arc::new(FakeFactory::default());
    (
        WorkerHost {
            factory: factory.clone(),
            tenant_id: "t1".to_string(),
            namespace: "ns1".to_string(),
        },
        factory,
    )
}
