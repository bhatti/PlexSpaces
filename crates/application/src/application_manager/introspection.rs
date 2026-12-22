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

//! Read-only views of the applications (state, info, metrics) and the `ApplicationManager`
//! trait implementation other crates reach the manager through.
//!
//! Every view is scoped to the tenant of the caller's context: another tenant's application
//! reads as absent.

use super::state::{AppKey, ApplicationInstance, ApplicationManagerImpl};
use async_trait::async_trait;
use plexspaces_actor::ApplicationManager as ApplicationManagerTrait;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::v1::application::ApplicationState;

impl ApplicationManagerImpl {
    /// Info of every application of the caller's tenant whose namespace the caller may reach,
    /// sorted by name, read under one lock. A listing is not an info request per application,
    /// so it does not count as one.
    ///
    /// Decision: an application's name is the namespace it runs in, so the row predicate is the
    /// context's own `authorize_namespace(name)`: auth-off, system, admin and wildcard contexts
    /// see the whole tenant, a restricted caller only the applications named in its grant (a
    /// tenant-wide list filters where a point operation would refuse). A per-row check needs the
    /// point rule itself; `plexspaces_common::namespaces_grant_lists` (the same rule as a set)
    /// serves storage queries that filter by a set. Rejected: a hand-written copy of the grant
    /// rule here.
    pub async fn list_application_infos(
        &self,
        ctx: &RequestContext,
    ) -> Vec<plexspaces_proto::application::v1::ApplicationInfo> {
        let tenant_id = ctx.tenant_id();
        let apps = self.applications.read().await;
        let mut infos: Vec<_> = apps
            .iter()
            .filter(|(key, _)| key.tenant_id == tenant_id)
            .filter(|(key, _)| ctx.authorize_namespace(&key.name).is_ok())
            .map(|(key, instance)| Self::application_info(key, instance))
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    /// Get application information (internal implementation)
    async fn get_application_info_impl(
        &self,
        key: &AppKey,
    ) -> Option<plexspaces_proto::application::v1::ApplicationInfo> {
        let apps = self.applications.read().await;
        let instance = apps.get(key)?;
        Some(Self::application_info(key, instance))
    }

    /// Maps the lifecycle state to the proto status. Owns the state-to-status table.
    fn proto_status(
        state: &ApplicationState,
    ) -> plexspaces_proto::application::v1::ApplicationStatus {
        // Created and Running both map to RUNNING: there is no separate activate/deactivate state.
        use plexspaces_proto::application::v1::ApplicationStatus as ProtoApplicationStatus;
        match state {
            ApplicationState::ApplicationStateUnspecified => {
                ProtoApplicationStatus::ApplicationStatusUnspecified
            }
            ApplicationState::ApplicationStateCreated => {
                ProtoApplicationStatus::ApplicationStatusRunning
            } // Created maps to Running (active by default)
            ApplicationState::ApplicationStateStarting => {
                ProtoApplicationStatus::ApplicationStatusStarting
            }
            ApplicationState::ApplicationStateRunning => {
                ProtoApplicationStatus::ApplicationStatusRunning
            }
            ApplicationState::ApplicationStateStopping => {
                ProtoApplicationStatus::ApplicationStatusStopping
            }
            ApplicationState::ApplicationStateStopped => {
                ProtoApplicationStatus::ApplicationStatusStopped
            }
            ApplicationState::ApplicationStateFailed => {
                ProtoApplicationStatus::ApplicationStatusFailed
            }
        }
    }

    /// The reported metrics: stored ones with uptime recomputed from the monotonic clock, or
    /// defaults built from the tracked counts.
    fn info_metrics(
        instance: &ApplicationInstance,
    ) -> plexspaces_proto::application::v1::ApplicationMetrics {
        let current_uptime = if let Some(started_at) = instance.started_at {
            started_at.elapsed().as_secs()
        } else {
            instance.deployed_at.elapsed().unwrap_or_default().as_secs()
        };
        match instance.metrics.clone() {
            Some(mut m) => {
                m.uptime_seconds = current_uptime;
                m
            }
            None => Self::default_application_metrics(
                instance.tracked_actor_count,
                instance.tracked_supervisor_count,
                current_uptime,
            ),
        }
    }

    /// Builds the proto info of one registered application.
    fn application_info(
        key: &AppKey,
        instance: &ApplicationInstance,
    ) -> plexspaces_proto::application::v1::ApplicationInfo {
        use plexspaces_proto::application::v1::ApplicationInfo;
        use prost_types::Timestamp;

        let name = key.name.as_str();

        let status = Self::proto_status(&instance.state);

        // Calculate deployed_at timestamp from wall-clock time
        let deployed_at = instance
            .deployed_at
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| Timestamp {
                seconds: d.as_secs() as i64,
                nanos: d.subsec_nanos() as i32,
            });

        let metrics = Some(Self::info_metrics(instance));

        ApplicationInfo {
            application_id: name.to_string(),
            name: name.to_string(),
            tenant_id: key.tenant_id.clone(),
            version: instance.version.clone(),
            status: status.into(),
            deployed_at,
            metrics,
            // The application service authorizes an application by its name (see `AppKey`), so
            // that is the namespace it reports. The dashboard row of the same application takes
            // the namespace of its registry registration instead.
            namespace: name.to_string(),
        }
    }
}

// Implement ApplicationManager trait
#[async_trait]
impl ApplicationManagerTrait for ApplicationManagerImpl {
    async fn get_state(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::v1::application::ApplicationState> {
        // The namespace grant applies to every read, as `list_application_infos` applies it.
        ctx.authorize_namespace(name).ok()?;
        let key = Self::key(ctx, name);
        let apps = self.applications.read().await;
        apps.get(&key).map(|inst| inst.state.clone())
    }

    async fn list_applications(&self, ctx: &RequestContext) -> Vec<String> {
        let tenant_id = ctx.tenant_id();
        let apps = self.applications.read().await;
        apps.keys()
            .filter(|key| key.tenant_id == tenant_id)
            .filter(|key| ctx.authorize_namespace(&key.name).is_ok())
            .map(|key| key.name.clone())
            .collect()
    }

    async fn is_shutdown_requested(&self) -> bool {
        *self.shutdown.borrow()
    }

    async fn get_application_info(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::application::v1::ApplicationInfo> {
        ctx.authorize_namespace(name).ok()?;
        let key = Self::key(ctx, name);
        let info = self.get_application_info_impl(&key).await?;
        // The name comes from the caller, so it is never a label; the bounded scope is.
        let scope = self.scope(&key);
        metrics::counter!("plexspaces_node_application_info_requests_total",
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .increment(1);
        Some(info)
    }

    async fn get_application_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::application::v1::ApplicationMetrics> {
        ctx.authorize_namespace(name).ok()?;
        let key = Self::key(ctx, name);
        self.get_application_info_impl(&key)
            .await
            .and_then(|info| info.metrics)
    }

    async fn merge_application_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
        metrics: plexspaces_proto::application::v1::ApplicationMetrics,
    ) -> Result<(), String> {
        let key = Self::key(ctx, name);
        self.merge_metrics(ctx, &key.name, metrics)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn get_node_context(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::ApplicationNode>> {
        ApplicationManagerImpl::get_node_context(self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::application::v1::ApplicationStatus as Status;

    #[test]
    fn every_lifecycle_state_maps_to_its_proto_status() {
        let table = [
            (
                ApplicationState::ApplicationStateUnspecified,
                Status::ApplicationStatusUnspecified,
            ),
            // Created reads as running: a registered application is active by default.
            (
                ApplicationState::ApplicationStateCreated,
                Status::ApplicationStatusRunning,
            ),
            (
                ApplicationState::ApplicationStateStarting,
                Status::ApplicationStatusStarting,
            ),
            (
                ApplicationState::ApplicationStateRunning,
                Status::ApplicationStatusRunning,
            ),
            (
                ApplicationState::ApplicationStateStopping,
                Status::ApplicationStatusStopping,
            ),
            (
                ApplicationState::ApplicationStateStopped,
                Status::ApplicationStatusStopped,
            ),
            (
                ApplicationState::ApplicationStateFailed,
                Status::ApplicationStatusFailed,
            ),
        ];

        for (state, status) in table {
            assert_eq!(
                ApplicationManagerImpl::proto_status(&state),
                status,
                "{state:?}"
            );
        }
    }
}
