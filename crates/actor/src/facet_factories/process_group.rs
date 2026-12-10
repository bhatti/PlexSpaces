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

//! Factory for the process group facet and the adapter that exposes the node process group service to it.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::config_priority;

use crate::{ProcessGroupService, RequestContext};

/// Factory for creating ProcessGroupFacet instances
///
/// ## Purpose
/// Creates ProcessGroupFacet instances over the node's ProcessGroupService (configured in the
/// runtime config).
pub struct ProcessGroupFacetFactory {
    process_groups: Arc<dyn ProcessGroupService>,
}

impl ProcessGroupFacetFactory {
    /// Create a new ProcessGroupFacetFactory
    ///
    /// ## Arguments
    /// * `process_groups` - The node's process group service
    pub fn new(process_groups: Arc<dyn ProcessGroupService>) -> Self {
        Self { process_groups }
    }
}

#[async_trait]
impl FacetFactory for ProcessGroupFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::capabilities::process_groups::{
            ProcessGroupFacet, PROCESS_GROUP_FACET_DEFAULT_PRIORITY,
        };

        let priority = config_priority(&config, PROCESS_GROUP_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(ProcessGroupFacet::new(
            Arc::new(ProcessGroupRegistryAdapter {
                inner: Arc::clone(&self.process_groups),
            }),
            config,
            priority,
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "process_group".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority:
                plexspaces_facet::capabilities::process_groups::PROCESS_GROUP_FACET_DEFAULT_PRIORITY,
        }
    }
}

/// Adapter that converts core::ProcessGroupService to facet::ProcessGroupBackend trait
struct ProcessGroupRegistryAdapter {
    inner: Arc<dyn ProcessGroupService>,
}

#[async_trait]
impl plexspaces_facet::capabilities::process_groups::ProcessGroupBackend
    for ProcessGroupRegistryAdapter
{
    async fn create_group(&self, ctx: &RequestContext, group_name: &str) -> Result<(), String> {
        self.inner
            .create_group(ctx, group_name)
            .await
            .map_err(|e| e.to_string())
    }

    async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: Vec<String>,
    ) -> Result<(), String> {
        self.inner
            .join_group(ctx, group_name, actor_id, topics)
            .await
            .map_err(|e| e.to_string())
    }

    async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), String> {
        self.inner
            .leave_group(ctx, group_name, actor_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String> {
        self.inner
            .get_members(ctx, group_name)
            .await
            .map_err(|e| e.to_string())
    }

    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String> {
        self.inner
            .get_local_members(ctx, group_name)
            .await
            .map_err(|e| e.to_string())
    }

    async fn list_groups(&self, ctx: &RequestContext) -> Result<Vec<String>, String> {
        self.inner.list_groups(ctx).await.map_err(|e| e.to_string())
    }

    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Vec<u8>,
    ) -> Result<Vec<String>, String> {
        // ProcessGroupService::publish_to_group takes Message, not Vec<u8>
        use crate::Message;
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            payload: message,
            ..Default::default()
        };

        let recipient_count = self
            .inner
            .publish_to_group(ctx, group_name, topic, msg)
            .await
            .map_err(|e| e.to_string())?
            .delivered;

        // Get members to return as recipients
        let members = self.get_members(ctx, group_name).await?;
        // Return first N members where N = recipient_count
        Ok(members.into_iter().take(recipient_count as usize).collect())
    }
}
