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

//! Lifecycle event subscription and publication.
//!
//! Each subscriber has its own bounded queue and a tenant scope: it receives the events of its
//! own tenant only (the system scope receives every tenant's). A subscriber that cannot keep up
//! loses events (counted, never blocking the actors that publish them). A subscriber whose
//! receiver was dropped is removed on the next publish or subscribe, and the number of live
//! subscribers per registry is capped at [`MAX_LIFECYCLE_SUBSCRIBERS`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use plexspaces_proto::actor_lifecycle_event::EventType;
use plexspaces_proto::ActorLifecycleEvent;
use prost_types::Timestamp;
use tokio::sync::mpsc;

use super::ActorRegistry;
use crate::{ActorId, RequestContext, RequestContextExt};

/// Events a subscriber may have queued before further events for it are dropped.
pub const LIFECYCLE_SUBSCRIBER_CAPACITY: usize = 1024;

/// Most lifecycle subscribers one registry serves at a time; further subscriptions are refused
/// with [`TooManyLifecycleSubscribers`] until one ends. Each subscriber holds a queue of
/// [`LIFECYCLE_SUBSCRIBER_CAPACITY`] events, so the cap bounds that memory.
pub const MAX_LIFECYCLE_SUBSCRIBERS: usize = 256;

/// The registry already serves [`MAX_LIFECYCLE_SUBSCRIBERS`] subscribers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("at most {MAX_LIFECYCLE_SUBSCRIBERS} lifecycle subscriptions are served at a time")]
pub struct TooManyLifecycleSubscribers;

/// Identifies one lifecycle subscription, for [`ActorRegistry::unsubscribe_lifecycle_events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleSubscriptionId(u64);

/// A lifecycle subscription: the events of the subscriber's tenant, in order.
#[derive(Debug)]
pub struct LifecycleSubscription {
    /// Pass to [`ActorRegistry::unsubscribe_lifecycle_events`] to end the subscription; the
    /// receiver then yields `None`.
    pub id: LifecycleSubscriptionId,
    /// The events. Closed when the subscription ends.
    pub events: mpsc::Receiver<ActorLifecycleEvent>,
}

/// One registered subscriber.
pub(super) struct LifecycleSubscriber {
    id: u64,
    /// The tenant whose events it receives; `None` receives every tenant's (system scope).
    tenant_id: Option<String>,
    sender: mpsc::Sender<ActorLifecycleEvent>,
}

/// The subscribers of a registry and the source of their ids.
#[derive(Default)]
pub(super) struct LifecycleSubscribers {
    next_id: AtomicU64,
    subscribers: Mutex<Vec<LifecycleSubscriber>>,
}

/// A lifecycle event for `actor_id` of `tenant_id`, stamped with the current time.
pub(crate) fn lifecycle_event(
    tenant_id: &str,
    actor_id: &ActorId,
    event_type: EventType,
) -> ActorLifecycleEvent {
    let now = chrono::Utc::now();
    ActorLifecycleEvent {
        actor_id: actor_id.to_string(),
        tenant_id: tenant_id.to_string(),
        timestamp: Some(Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        event_type: Some(event_type),
    }
}

impl ActorRegistry {
    /// Subscribes to the lifecycle events of the tenant of `ctx` (every tenant's for the system
    /// scope), for observability backends (Prometheus, StatsD, OpenTelemetry, ...).
    ///
    /// The subscription has a queue of [`LIFECYCLE_SUBSCRIBER_CAPACITY`] events; when it is full
    /// further events for this subscriber are dropped and counted in
    /// `plexspaces_actor_lifecycle_events_dropped_total`.
    ///
    /// # Errors
    /// [`TooManyLifecycleSubscribers`] while [`MAX_LIFECYCLE_SUBSCRIBERS`] subscriptions are live
    /// (subscriptions whose receiver was dropped do not count).
    pub fn subscribe_lifecycle_events(
        &self,
        ctx: &RequestContext,
    ) -> Result<LifecycleSubscription, TooManyLifecycleSubscribers> {
        let tenant_id = (!ctx.is_system_admin()).then(|| ctx.tenant_id().to_string());
        let mut subscribers = self
            .lifecycle_subscribers
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscribers.retain(|subscriber| !subscriber.sender.is_closed());
        if subscribers.len() >= MAX_LIFECYCLE_SUBSCRIBERS {
            return Err(TooManyLifecycleSubscribers);
        }
        let (sender, events) = mpsc::channel(LIFECYCLE_SUBSCRIBER_CAPACITY);
        let id = self
            .lifecycle_subscribers
            .next_id
            .fetch_add(1, Ordering::Relaxed);
        subscribers.push(LifecycleSubscriber {
            id,
            tenant_id,
            sender,
        });
        Ok(LifecycleSubscription {
            id: LifecycleSubscriptionId(id),
            events,
        })
    }

    /// Ends one subscription (its receiver yields `None`); other subscribers are unaffected.
    /// Unknown ids are ignored.
    pub fn unsubscribe_lifecycle_events(&self, id: LifecycleSubscriptionId) {
        self.lifecycle_subscribers
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|subscriber| subscriber.id != id.0);
    }

    /// Publishes a lifecycle event to the subscribers of its tenant. Never blocks: a subscriber
    /// whose queue is full misses the event, and every subscriber whose receiver is gone is
    /// removed, whichever tenant the event belongs to.
    pub fn publish_lifecycle_event(&self, event: ActorLifecycleEvent) {
        let mut subscribers = self
            .lifecycle_subscribers
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscribers.retain(|subscriber| {
            if subscriber.sender.is_closed() {
                return false;
            }
            let wanted = subscriber
                .tenant_id
                .as_deref()
                .is_none_or(|tenant| tenant == event.tenant_id);
            if !wanted {
                return true;
            }
            match subscriber.sender.try_send(event.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Deliberately without tenant or namespace labels: the drop is a property
                    // of one slow subscriber (a system-scope subscriber receives every
                    // tenant's events), not of the tenant that produced the event.
                    metrics::counter!("plexspaces_actor_lifecycle_events_dropped_total")
                        .increment(1);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }

    /// Number of registered lifecycle subscribers.
    #[cfg(test)]
    pub(crate) fn lifecycle_subscriber_count(&self) -> usize {
        self.lifecycle_subscribers
            .subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::v1::actor::ActorCreated;

    async fn registry() -> ActorRegistry {
        ActorRegistry::new(
            "node".to_string(),
            crate::in_memory_object_registry().await,
            std::sync::Arc::new(crate::NoMetricScopes),
        )
    }

    fn scope(tenant: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
    }

    fn created(tenant: &str, name: &str) -> ActorLifecycleEvent {
        let id = ActorId::new(name, "worker", "ns", "node").unwrap();
        lifecycle_event(tenant, &id, EventType::Created(ActorCreated {}))
    }

    #[tokio::test]
    async fn a_subscriber_receives_only_the_events_of_its_tenant() {
        let registry = registry().await;
        let mut a = registry
            .subscribe_lifecycle_events(&scope("tenant-a"))
            .unwrap();
        let mut system = registry
            .subscribe_lifecycle_events(&RequestContext::system_admin())
            .unwrap();

        registry.publish_lifecycle_event(created("tenant-b", "b1"));
        registry.publish_lifecycle_event(created("tenant-a", "a1"));

        let first = a.events.recv().await.unwrap();
        assert_eq!(first.tenant_id, "tenant-a");
        assert_eq!(
            a.events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
            "tenant-b's event was filtered out"
        );
        assert_eq!(system.events.recv().await.unwrap().tenant_id, "tenant-b");
        assert_eq!(system.events.recv().await.unwrap().tenant_id, "tenant-a");
    }

    #[tokio::test]
    async fn unsubscribing_ends_only_that_subscription() {
        let registry = registry().await;
        let mut gone = registry.subscribe_lifecycle_events(&scope("t")).unwrap();
        let mut kept = registry.subscribe_lifecycle_events(&scope("t")).unwrap();

        registry.unsubscribe_lifecycle_events(gone.id);
        registry.publish_lifecycle_event(created("t", "x"));

        assert!(gone.events.recv().await.is_none(), "the receiver is closed");
        assert_eq!(kept.events.recv().await.unwrap().tenant_id, "t");
        assert_eq!(registry.lifecycle_subscriber_count(), 1);
    }

    #[tokio::test]
    async fn dropped_receivers_are_pruned_on_the_next_publish_of_any_tenant() {
        let registry = registry().await;
        let dropped = registry.subscribe_lifecycle_events(&scope("t")).unwrap();
        let _kept = registry.subscribe_lifecycle_events(&scope("t")).unwrap();
        drop(dropped);
        assert_eq!(
            registry.lifecycle_subscriber_count(),
            2,
            "nothing prunes it yet"
        );

        // An event of another tenant would not have reached the dropped subscriber.
        registry.publish_lifecycle_event(created("other-tenant", "x"));

        assert_eq!(registry.lifecycle_subscriber_count(), 1);
    }

    #[tokio::test]
    async fn the_number_of_live_subscribers_is_capped_and_dropped_receivers_free_a_slot() {
        let registry = registry().await;
        let mut live = Vec::new();
        for _ in 0..MAX_LIFECYCLE_SUBSCRIBERS {
            live.push(registry.subscribe_lifecycle_events(&scope("t")).unwrap());
        }

        assert_eq!(
            registry
                .subscribe_lifecycle_events(&scope("t"))
                .unwrap_err(),
            TooManyLifecycleSubscribers
        );

        // Ending subscriptions (unsubscribe or dropped receiver) makes room again.
        registry.unsubscribe_lifecycle_events(live.pop().unwrap().id);
        drop(live.pop());
        let first = registry.subscribe_lifecycle_events(&scope("t"));
        let second = registry.subscribe_lifecycle_events(&scope("t"));
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(
            registry
                .subscribe_lifecycle_events(&scope("t"))
                .unwrap_err(),
            TooManyLifecycleSubscribers
        );
    }

    #[tokio::test]
    async fn a_slow_subscriber_loses_events_instead_of_growing_without_bound() {
        let registry = registry().await;
        let mut slow = registry.subscribe_lifecycle_events(&scope("t")).unwrap();

        for n in 0..LIFECYCLE_SUBSCRIBER_CAPACITY + 10 {
            registry.publish_lifecycle_event(created("t", &format!("a{n}")));
        }

        let mut received = 0;
        while slow.events.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, LIFECYCLE_SUBSCRIBER_CAPACITY);
        assert_eq!(
            registry.lifecycle_subscriber_count(),
            1,
            "a full queue is not a closed one"
        );
    }
}
