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

//! Per-service serving status.

use plexspaces_proto::system::v1::ServingStatus;

use super::reporter::PlexSpacesHealthReporter;

impl PlexSpacesHealthReporter {
    /// Sets the serving status of one gRPC service (e.g. `plexspaces.actor.v1.ActorService`)
    /// and publishes it to watchers.
    pub async fn set_service_status(&self, service_name: &str, status: ServingStatus) {
        let status_i32 = status as i32;
        {
            let mut service_status = self.service_status.write().await;
            let status_to_insert = match status_i32 {
                1 => ServingStatus::ServingStatusServing,
                2 => ServingStatus::ServingStatusNotServing,
                _ => ServingStatus::ServingStatusUnknown,
            };
            service_status.insert(service_name.to_string(), status_to_insert);
        }
        // The node's `grpc.health.v1` service answers `Check` and `Watch` from this table
        // (through the published snapshot), not from the `tonic-health` reporter, which only
        // the core services mirror.
        self.publish().await;

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                service = service_name,
                status = status_i32,
                "Service health status updated"
            );
        }
    }

    /// The status of `service_name`, or `ServingStatusUnknown` if it was never set.
    pub async fn get_service_status(&self, service_name: &str) -> ServingStatus {
        let service_status = self.service_status.read().await;
        service_status
            .get(service_name)
            .cloned()
            .unwrap_or(ServingStatus::ServingStatusUnknown)
    }

    /// A copy of every tracked service status.
    pub async fn get_all_service_statuses(
        &self,
    ) -> std::collections::HashMap<String, ServingStatus> {
        let service_status = self.service_status.read().await;
        service_status.clone()
    }
}
