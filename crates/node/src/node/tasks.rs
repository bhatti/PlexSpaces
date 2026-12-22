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

//! The node's background tasks (`runtime.tasks`): queues drained by elastic-pool workers.
//!
//! Startup builds the task service when the release configures queues and registers it on the
//! locator; shutdown stops it with the pools, whose workers it is running tasks on. A task is
//! run by asking the checked-out worker actor through the actor registry, so it takes the same
//! routing and tenant checks as any other message.

use super::definition::Node;
use super::error::NodeError;
use async_trait::async_trait;
use plexspaces_actor::{ActorRegistry, ServiceLocator as _};
use plexspaces_common::task_service::TaskWorkerClient;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::tasks::v1::TaskSpec;
use plexspaces_service_traits::ActorId;
use plexspaces_services::{TaskService, TaskServiceDeps};
use std::sync::Arc;
use std::time::Duration;

/// Runs a task by asking the worker actor its method.
struct RegistryTaskWorker {
    registry: Arc<ActorRegistry>,
}

#[async_trait]
impl TaskWorkerClient for RegistryTaskWorker {
    async fn run(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        spec: &TaskSpec,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let target =
            ActorId::from_canonical(actor_id).map_err(|e| format!("bad worker id: {e}"))?;
        let message = Message {
            id: ulid::Ulid::new().to_string(),
            payload: spec.payload.clone(),
            message_type: spec.method.clone(),
            receiver_id: target.to_string(),
            headers: spec.headers.clone(),
            ..Default::default()
        };
        self.registry
            .ask(ctx, &target, message, timeout)
            .await
            .map(|reply| reply.payload)
            .map_err(|e| e.to_string())
    }
}

impl Node {
    /// Starts the task service when `runtime.tasks` configures queues; otherwise registers
    /// nothing.
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] for an invalid queue, or a node missing what tasks need (the
    /// key-value store for records, the elastic pool service for workers).
    pub(super) async fn start_tasks(&self) -> Result<(), NodeError> {
        let Some(runtime) = self.service_locator.get_runtime_config().await else {
            return Ok(());
        };
        if runtime.tasks.is_empty() {
            return Ok(());
        }
        let config_error =
            |what: &str| NodeError::ConfigError(format!("runtime.tasks needs {what}"));
        let store = self
            .service_locator
            .get_keyvalue_store()
            .await
            .ok_or_else(|| config_error("the key-value store"))?;
        let pools = self
            .service_locator
            .get_elastic_pool_service()
            .await
            .ok_or_else(|| config_error("the elastic pool service"))?;
        let registry = self.actor_registry().await?;
        let service = TaskService::start(TaskServiceDeps {
            queues: runtime.tasks.clone(),
            quota: runtime.task_quota,
            repository: self.service_locator.get_channel_repository().await,
            store,
            pools,
            worker: Arc::new(RegistryTaskWorker { registry }),
            bus: self.service_locator.event_bus(),
            clock: self.service_locator.clock(),
        })
        .map_err(|e| NodeError::ConfigError(format!("tasks: {e}")))?;
        self.service_locator.register_task_service(service).await;
        Ok(())
    }

    /// Stops the task workers; running tasks finish within `wait`. Runs before the pools stop,
    /// because a running task holds a pool worker.
    pub(super) async fn stop_tasks(&self, wait: Duration) {
        if let Some(tasks) = self.service_locator.get_task_service().await {
            tasks.shutdown(wait).await;
        }
    }
}
