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

//! Resource-aware scheduling of a node (Phase 4) and task routing to shard groups (Phase 5).
//!
//! Startup builds the scheduler state store, the scheduling request channel, the lease-based
//! background scheduler and the task router, stores the handles on the node (shutdown stops
//! them) and returns the gRPC service that accepts scheduling requests.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::ServiceLocator as _;
use plexspaces_channel::InMemoryChannel;
use plexspaces_proto::channel::v1::{
    ChannelConfig, ChannelProvider, DeliveryGuarantee, OrderingGuarantee,
};
use plexspaces_scheduler::{
    background::BackgroundScheduler, capacity_tracker::CapacityTracker,
    state_store::SchedulingStateStore, SchedulingServiceImpl, TaskRouter,
};
use std::sync::Arc;

/// Lease duration of the background scheduler: 60 seconds (longer to reduce renewal pressure).
const SCHEDULER_LEASE_DURATION_SECS: u32 = 60;
/// Heartbeat interval of the background scheduler: 15 seconds. It must stay below a third of the
/// lease duration so renewals happen well before expiration even with delays.
const SCHEDULER_HEARTBEAT_INTERVAL_SECS: u32 = 15;

impl Node {
    /// Creates the scheduling components, starts the background scheduler and installs the task
    /// router, then returns the scheduling gRPC service.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the state store, the object registry, the lock manager
    /// or the scheduling channel cannot be created; a missing state store is fatal for startup.
    pub(super) async fn start_scheduling(&self) -> Result<SchedulingServiceImpl, NodeError> {
        let state_store = self.create_scheduler_state_store().await?;

        // Create capacity tracker
        // CapacityTracker needs ObjectRegistry, get it from ServiceLocator
        let object_registry = self
            .service_locator
            .get_object_registry()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("ObjectRegistry not found in ServiceLocator".to_string())
            })?;
        // CapacityTracker uses trait ObjectRegistry
        let capacity_tracker = Arc::new(CapacityTracker::new(object_registry));

        let request_channel = Self::create_scheduling_request_channel().await?;

        // Create scheduling service
        // Tenant, namespace and grant come from auth (JWT/mTLS) through the request context.
        let scheduling_service = SchedulingServiceImpl::new(
            state_store.clone(),
            request_channel.clone(),
            capacity_tracker.clone(),
        );

        self.start_background_scheduler(state_store, capacity_tracker, request_channel)
            .await?;
        self.install_task_router().await;
        Ok(scheduling_service)
    }

    /// Create state store using the shared database config from RuntimeConfig.db.
    async fn create_scheduler_state_store(
        &self,
    ) -> Result<Arc<dyn SchedulingStateStore>, NodeError> {
        use plexspaces_scheduler::state_store::create_state_store_from_shared_db;

        let shared_db = self.get_shared_database_config().await;
        match create_state_store_from_shared_db(&shared_db).await {
            Ok(store) => Ok(store),
            Err(e) => {
                // FATAL: Cannot create state store - fail startup
                let error_msg = format!(
                    "FATAL: Failed to create scheduler state store with shared database '{}': {}. Cannot proceed without database access.",
                    shared_db.connection_string, e
                );
                tracing::error!(error = %e, connection_string = %shared_db.connection_string, "{}", error_msg);
                Err(NodeError::ConfigError(error_msg))
            }
        }
    }

    /// Create the `scheduling:requests` channel.
    async fn create_scheduling_request_channel() -> Result<Arc<InMemoryChannel>, NodeError> {
        let request_channel_config = ChannelConfig {
            name: "scheduling:requests".to_string(),
            provider: ChannelProvider::ChannelProviderInMemory as i32,
            capacity: 1000,
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
            ..Default::default()
        };
        Ok(Arc::new(
            InMemoryChannel::new(
                &crate::service_wrappers::scheduler_channel_scope(),
                request_channel_config.clone(),
            )
            .await
            .map_err(|e| {
                NodeError::ConfigError(format!("Failed to create scheduling channel: {}", e))
            })?,
        ))
    }

    /// Creates the background scheduler, stores it on the node and starts it without blocking.
    async fn start_background_scheduler(
        &self,
        state_store: Arc<dyn SchedulingStateStore>,
        capacity_tracker: Arc<CapacityTracker>,
        request_channel: Arc<InMemoryChannel>,
    ) -> Result<(), NodeError> {
        // The LockManager is created during initialize_services; the scheduler uses
        // plexspaces_keyvalue::locks::LockManager directly.
        let lock_manager = self.service_locator.get_lock_manager().await
            .ok_or_else(|| NodeError::ConfigError("LockManager not found in ServiceLocator. Ensure initialize_services() has been called.".to_string()))?;

        let background_scheduler = Arc::new(BackgroundScheduler::new(
            self.id.as_str().to_string(),
            lock_manager,
            state_store,
            capacity_tracker,
            request_channel,
            SCHEDULER_LEASE_DURATION_SECS,
            SCHEDULER_HEARTBEAT_INTERVAL_SECS,
        ));

        // Store background scheduler in Node (before starting)
        {
            let mut scheduler = self.background_scheduler.write().await;
            *scheduler = Some(background_scheduler.clone());
        }

        // Start background scheduler in background task (non-blocking)
        let scheduler_for_start = background_scheduler.clone();
        tokio::spawn(async move {
            if let Err(e) = scheduler_for_start.start().await {
                tracing::warn!("Background scheduler error: {}", e);
            }
        });
        Ok(())
    }

    /// Task router: one channel per shard group, in the group's own tenant scope. These
    /// node-internal channels live in the node's `scheduler_channels` registry (actors cannot
    /// reach them through the locator's tenant-scoped service); `shutdown` closes them.
    async fn install_task_router(&self) {
        let channel_service_for_router = self.scheduler_channels.clone();
        let task_router = Arc::new(TaskRouter::new(move |scope, group_name| {
            let channel_service = channel_service_for_router.clone();
            async move {
                channel_service
                    .channel_in_scope(&scope, &group_name)
                    .await
                    .map_err(|e| format!("Failed to get/create channel {}: {}", group_name, e))
            }
        }));

        // Store task router in Node
        {
            let mut router = self.task_router.write().await;
            *router = Some(task_router.clone());
        }

        // Register TaskRouter in ServiceLocator for ShardGroup integration
        self.service_locator()
            .register_task_router(task_router.clone())
            .await;
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!("✅ TaskRouter registered in ServiceLocator");
        }
    }
}
