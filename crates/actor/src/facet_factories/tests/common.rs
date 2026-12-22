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

//! Shared fixtures for facet factory tests.

use std::sync::Arc;

use crate::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use async_trait::async_trait;
use plexspaces_keyvalue::locks::MemoryLockManager;

use crate::facet_factories::{
    HttpClientFacetFactory, LocatorOutboundHttpClient, LockFacetFactory, ProcessGroupFacetFactory,
    RegistryFacetFactory,
};
use crate::{ObjectRegistry, ProcessGroupService, RequestContext};

/// An HTTP client factory over a locator that has no client.
pub(super) fn http_client_factory() -> HttpClientFacetFactory {
    HttpClientFacetFactory::new(Arc::new(LocatorOutboundHttpClient::new(Arc::new(
        crate::TestServiceLocatorStub::new(),
    ))))
}

pub(super) async fn object_registry() -> Arc<dyn ObjectRegistry> {
    let repo =
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap();
    Arc::new(ObjectRegistryImpl::new(Arc::new(repo)))
}

#[derive(Default)]
pub(super) struct TestProcessGroupService;

#[async_trait]
impl ProcessGroupService for TestProcessGroupService {
    async fn create_group(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn delete_group(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn join_group(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
        _actor_id: &str,
        _topics: Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn leave_group(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
        _actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    async fn get_members(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Vec::new())
    }

    async fn get_local_members(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Vec::new())
    }

    async fn list_groups(
        &self,
        _ctx: &RequestContext,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Vec::new())
    }

    async fn publish_to_group(
        &self,
        _ctx: &RequestContext,
        _group_name: &str,
        _topic: Option<&str>,
        _message: crate::Message,
    ) -> Result<plexspaces_service_traits::PublishOutcome, Box<dyn std::error::Error + Send + Sync>>
    {
        Ok(Default::default())
    }
}

pub(super) fn lock_factory() -> LockFacetFactory {
    LockFacetFactory::new(Arc::new(MemoryLockManager::new()))
}

pub(super) async fn registry_factory() -> RegistryFacetFactory {
    RegistryFacetFactory::new(object_registry().await, true)
}

pub(super) fn process_group_factory() -> ProcessGroupFacetFactory {
    ProcessGroupFacetFactory::new(Arc::new(TestProcessGroupService))
}
