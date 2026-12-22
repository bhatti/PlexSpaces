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

//! An object registry for tests that need a registry which fails, panics or parks on removal,
//! fails listings, or counts its calls; the other tests use the real in-memory registry.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::object_registry::{
    DiscoverOptions, HeartbeatFailureOutcome, ObjectRegistry, RegisterResult, StaleObservation,
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// A registry that stores nothing and does no I/O, so a test on a paused clock can use it.
#[derive(Debug, Default)]
pub struct NullObjectRegistry;

#[async_trait]
impl ObjectRegistry for NullObjectRegistry {
    async fn lookup(
        &self,
        _: &RequestContext,
        _: &str,
        _: Option<ObjectType>,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        Ok(None)
    }

    async fn lookup_full(
        &self,
        _: &RequestContext,
        _: ObjectType,
        _: &str,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        Ok(None)
    }

    async fn register(&self, _: &RequestContext, _: ObjectRegistration) -> Result<(), Failure> {
        Ok(())
    }

    async fn discover(
        &self,
        _: &RequestContext,
        _: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, Failure> {
        Ok(Vec::new())
    }

    async fn unregister(&self, _: &RequestContext, _: ObjectType, _: &str) -> Result<(), Failure> {
        Ok(())
    }

    async fn heartbeat(&self, _: &RequestContext, _: ObjectType, _: &str) -> Result<(), Failure> {
        Ok(())
    }

    async fn record_stale_heartbeat_failure(
        &self,
        _: &RequestContext,
        _: ObjectType,
        _: &str,
        _: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, Failure> {
        Err("the stale-heartbeat path is not used".into())
    }
}

/// Wraps a registry and injects the faults a test asks for; every other call, including the
/// trait's provided methods, is forwarded to the wrapped registry.
pub struct FaultyObjectRegistry {
    inner: Arc<dyn ObjectRegistry>,
    unregister_fails: bool,
    unregister_all_fails: bool,
    unregister_panics_for: Option<&'static str>,
    park_first_unregister: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    discover_fails: bool,
    discovers: AtomicUsize,
    marking_fails: AtomicBool,
    marked_dead: Mutex<Vec<String>>,
}

impl FaultyObjectRegistry {
    /// A registry that forwards everything to `inner` until a fault is added.
    pub fn over(inner: Arc<dyn ObjectRegistry>) -> Self {
        Self {
            inner,
            unregister_fails: false,
            unregister_all_fails: false,
            unregister_panics_for: None,
            park_first_unregister: Mutex::new(None),
            discover_fails: false,
            discovers: AtomicUsize::new(0),
            marking_fails: AtomicBool::new(false),
            marked_dead: Mutex::new(Vec::new()),
        }
    }

    /// Every removal fails.
    pub fn failing_unregister(mut self) -> Self {
        self.unregister_fails = true;
        self
    }

    /// The removal of a whole scope (`unregister_all`) fails.
    pub fn failing_unregister_all(mut self) -> Self {
        self.unregister_all_fails = true;
        self
    }

    /// A removal of an id containing `victim` panics.
    pub fn panicking_unregister_of(mut self, victim: &'static str) -> Self {
        self.unregister_panics_for = Some(victim);
        self
    }

    /// The first removal signals `entered` and never returns; later ones follow the other faults.
    pub fn parking_first_unregister(self, entered: tokio::sync::oneshot::Sender<()>) -> Self {
        *self.park_first_unregister.lock().unwrap() = Some(entered);
        self
    }

    /// Every listing fails (it is still counted).
    pub fn failing_discover(mut self) -> Self {
        self.discover_fails = true;
        self
    }

    /// While set, `mark_objects_dead_by_node` fails.
    pub fn set_marking_fails(&self, fails: bool) {
        self.marking_fails.store(fails, Ordering::SeqCst);
    }

    /// The number of `discover` calls so far.
    pub fn discovers(&self) -> usize {
        self.discovers.load(Ordering::SeqCst)
    }

    /// The nodes `mark_objects_dead_by_node` succeeded for, in call order.
    pub fn marked_dead(&self) -> Vec<String> {
        self.marked_dead.lock().unwrap().clone()
    }
}

#[async_trait]
impl ObjectRegistry for FaultyObjectRegistry {
    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<ObjectType>,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        self.inner.lookup(ctx, object_id, object_type).await
    }

    async fn lookup_full(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        self.inner.lookup_full(ctx, object_type, object_id).await
    }

    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), Failure> {
        self.inner.register(ctx, registration).await
    }

    async fn discover(
        &self,
        ctx: &RequestContext,
        opts: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, Failure> {
        self.discovers.fetch_add(1, Ordering::SeqCst);
        if self.discover_fails {
            return Err("registry unavailable".into());
        }
        self.inner.discover(ctx, opts).await
    }

    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<String>, Failure> {
        self.inner
            .list_tenant_ids_by_object_type(ctx, object_type, offset, limit)
            .await
    }

    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> Result<usize, Failure> {
        self.inner
            .count_tenant_ids_by_object_type(ctx, object_type)
            .await
    }

    async fn unregister(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), Failure> {
        if let Some(victim) = self.unregister_panics_for {
            assert!(
                !object_id.contains(victim),
                "the registry panicked on removal"
            );
        }
        let entered = self.park_first_unregister.lock().unwrap().take();
        if let Some(entered) = entered {
            entered.send(()).ok();
            std::future::pending::<()>().await;
        }
        if self.unregister_fails {
            return Err("registry unavailable".into());
        }
        self.inner.unregister(ctx, object_type, object_id).await
    }

    async fn unregister_all(&self, ctx: &RequestContext) -> Result<u64, Failure> {
        if self.unregister_all_fails {
            return Err("registry unavailable".into());
        }
        self.inner.unregister_all(ctx).await
    }

    async fn heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), Failure> {
        self.inner.heartbeat(ctx, object_type, object_id).await
    }

    async fn lookup_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        self.inner.lookup_by_alias(ctx, alias).await
    }

    async fn register_with_unique_alias(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
        enforce_unique: bool,
    ) -> Result<RegisterResult, Failure> {
        self.inner
            .register_with_unique_alias(ctx, registration, enforce_unique)
            .await
    }

    async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<HealthStatus, Failure> {
        self.inner
            .record_heartbeat_failure(ctx, object_type, object_id)
            .await
    }

    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, Failure> {
        self.inner
            .record_stale_heartbeat_failure(ctx, object_type, object_id, observed)
            .await
    }

    async fn mark_objects_dead_by_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, Failure> {
        if self.marking_fails.load(Ordering::SeqCst) {
            return Err("registry unavailable".into());
        }
        let marked = self.inner.mark_objects_dead_by_node(ctx, node_id).await?;
        self.marked_dead.lock().unwrap().push(node_id.to_string());
        Ok(marked)
    }

    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, Failure> {
        self.inner
            .find_stale_heartbeats(ctx, threshold_seconds, object_type, limit)
            .await
    }
}
