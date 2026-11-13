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

//! Shutdown state and the node's reminder dispatcher.

use super::ServiceLocatorImpl;
use std::sync::Arc;

impl ServiceLocatorImpl {
    /// Check if node is shutting down
    ///
    /// ## Purpose
    /// Components can check this flag to determine if they should accept new requests.
    /// During shutdown, components should:
    /// - Stop accepting new requests
    /// - Complete in-progress requests
    /// - Send replies for completed requests
    ///
    /// ## Returns
    /// `true` if shutdown is in progress, `false` otherwise
    ///
    /// ## Note
    /// HealthService (PlexSpacesHealthReporter) is the source of truth for shutdown.
    /// HealthService.begin_shutdown() updates this flag via set_shutdown().
    /// This method reads the local flag which is kept in sync by HealthService.
    pub async fn is_shutting_down(&self) -> bool {
        // HealthService (PlexSpacesHealthReporter) is the source of truth
        // It updates this flag via set_shutdown() when begin_shutdown() is called
        *self.shutdown_flag.read().await
    }

    /// Set shutdown flag (called by HealthService during graceful shutdown)
    ///
    /// ## Purpose
    /// Called by HealthService when graceful shutdown begins. All components should
    /// check `is_shutting_down()` before accepting new requests.
    ///
    /// ## Note
    /// HealthService should be the source of truth. This method is called by
    /// HealthService.begin_shutdown() to update the ServiceLocator flag.
    pub async fn set_shutdown(&self, shutdown: bool) {
        {
            let mut flag = self.shutdown_flag.write().await;
            *flag = shutdown;
        }
        tracing::info!(
            "ServiceLocator shutdown flag set to: {} (via HealthService)",
            shutdown
        );
    }

    /// Register the node's reminder dispatcher so [`shutdown_reminder_service`] can stop it.
    ///
    /// # Errors
    /// Fails when a dispatcher is already registered: two dispatchers on one node would both
    /// poll and the first would be orphaned, running with no owner to stop it.
    ///
    /// [`shutdown_reminder_service`]: Self::shutdown_reminder_service
    pub async fn register_reminder_service(
        &self,
        service: Arc<plexspaces_journaling::ReminderService>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut registered = self.reminder_service.write().await;
        if registered.is_some() {
            return Err("a reminder service is already registered on this node".into());
        }
        *registered = Some(service);
        Ok(())
    }

    /// Stops the node's reminder dispatcher and waits for it to end; a no-op when none is
    /// registered or it is already stopped. Called by the node's shutdown sequence before the
    /// actors the dispatcher delivers to are stopped.
    pub async fn shutdown_reminder_service(&self) {
        // Cloned out so the lock is not held while the service winds down.
        let service = self.reminder_service.read().await.clone();
        if let Some(service) = service {
            service.shutdown().await;
        }
    }

    /// Wake handle of the registered reminder service, or `None` before it is registered.
    pub async fn get_reminder_wake_handle(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.reminder_service
            .read()
            .await
            .as_ref()
            .map(|service| service.wake_handle())
    }
}
