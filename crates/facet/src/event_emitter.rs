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

//! Event emitter facet: publishes an actor's events to the node event bus.
//!
//! An emitted event passes the facet's filters, then goes out as a typed
//! [`ActorEvent`] on the tenant topic
//! [`ActorEvent::TOPIC`](plexspaces_common::event_bus::BusEvent::TOPIC), in the actor's own tenant
//! and namespace (from the attach config). Never on a `sys/` topic: those belong to the
//! framework. A publish failure is logged and never fails the actor. Delivery is the bus's: a
//! hint to subscribers present now, so subscribers re-read state they care about.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::{Facet, FacetError, InterceptResult};
use plexspaces_common::event_bus::EventBus;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::events::v1::ActorEvent;

/// Most metadata entries carried on a published event.
const MAX_EVENT_METADATA_ENTRIES: usize = 16;
/// Longest metadata key or value (bytes) carried on a published event.
const MAX_EVENT_METADATA_BYTES: usize = 256;
/// Largest `data` payload (bytes) of a published event (the `ActorEvent.data` proto limit).
const MAX_EVENT_DATA_BYTES: usize = 65536;

/// Event emitter facet - adds event emission capability to any actor
pub struct EventEmitterFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,
    /// Facet priority (immutable)
    priority: i32,
    /// Event handlers/subscribers
    subscribers: Arc<RwLock<Vec<EventSubscriber>>>,
    /// Event filters
    filters: Vec<EventFilter>,
    /// Configuration (parsed from config_value)
    config: EventEmitterConfig,
    /// The node's event bus.
    bus: Arc<EventBus>,
    /// The actor's tenant and namespace, set on attach.
    scope: Option<RequestContext>,
    /// Canonical id of the actor this facet is attached to.
    actor_id: String,
}

/// Default priority for EventEmitterFacet
pub const EVENT_EMITTER_FACET_DEFAULT_PRIORITY: i32 = 10;

/// Configuration for event emitter facet
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventEmitterConfig {
    /// Whether to emit events asynchronously
    pub async_emit: bool,
    /// Maximum subscribers
    pub max_subscribers: usize,
    /// Event buffer size
    pub buffer_size: usize,
    /// Whether to log events
    pub log_events: bool,
}

impl Default for EventEmitterConfig {
    fn default() -> Self {
        EventEmitterConfig {
            async_emit: true,
            max_subscribers: 100,
            buffer_size: 1000,
            log_events: false,
        }
    }
}

/// Event subscriber
#[derive(Clone)]
pub struct EventSubscriber {
    /// Subscriber ID
    pub id: String,
    /// Actor reference to send events to
    pub actor_ref: String, // In real implementation, would be ActorRef
    /// Event types to subscribe to (None = all events)
    pub event_types: Option<Vec<String>>,
    /// Whether this subscription is active
    pub active: bool,
}

/// Event filter
#[derive(Clone)]
pub enum EventFilter {
    /// Only emit events of specific types
    TypeFilter(Vec<String>),
    /// Only emit events matching a pattern
    PatternFilter(String),
    /// Custom filter function
    Custom(Arc<dyn Fn(&Event) -> bool + Send + Sync>),
}

impl std::fmt::Debug for EventFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventFilter::TypeFilter(types) => f.debug_tuple("TypeFilter").field(types).finish(),
            EventFilter::PatternFilter(pattern) => {
                f.debug_tuple("PatternFilter").field(pattern).finish()
            }
            EventFilter::Custom(_) => f.debug_tuple("Custom").field(&"<function>").finish(),
        }
    }
}

/// Event structure
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    /// Event type
    pub event_type: String,
    /// Event data
    pub data: Value,
    /// Timestamp
    pub timestamp: u64,
    /// Source actor
    pub source: String,
    /// Metadata
    pub metadata: HashMap<String, String>,
}

impl EventEmitterFacet {
    /// Create an emitter that publishes its events through `bus`.
    pub fn new(config: Value, priority: i32, bus: Arc<EventBus>) -> Self {
        let mut emitter_config = EventEmitterConfig::default();
        // Parse config values manually (EventEmitterConfig doesn't implement Deserialize)
        if let Some(max_subscribers) = config.get("max_subscribers").and_then(|v| v.as_u64()) {
            emitter_config.max_subscribers = max_subscribers as usize;
        }
        if let Some(async_emit) = config.get("async_emit").and_then(|v| v.as_bool()) {
            emitter_config.async_emit = async_emit;
        }
        if let Some(buffer_size) = config.get("buffer_size").and_then(|v| v.as_u64()) {
            emitter_config.buffer_size = buffer_size as usize;
        }
        if let Some(log_events) = config.get("log_events").and_then(|v| v.as_bool()) {
            emitter_config.log_events = log_events;
        }
        EventEmitterFacet {
            config_value: config,
            priority,
            subscribers: Arc::new(RwLock::new(Vec::new())),
            filters: Vec::new(),
            config: emitter_config,
            bus,
            scope: None,
            actor_id: String::new(),
        }
    }

    /// Add a subscriber
    pub async fn add_subscriber(&self, subscriber: EventSubscriber) -> Result<(), FacetError> {
        let mut subs = self.subscribers.write().await;

        if subs.len() >= self.config.max_subscribers {
            return Err(FacetError::InvalidConfig(format!(
                "Maximum subscribers ({}) reached",
                self.config.max_subscribers
            )));
        }

        // Check if already subscribed
        if subs.iter().any(|s| s.id == subscriber.id) {
            return Err(FacetError::AlreadyAttached(subscriber.id));
        }

        subs.push(subscriber);
        Ok(())
    }

    /// Remove a subscriber
    pub async fn remove_subscriber(&self, subscriber_id: &str) -> Result<(), FacetError> {
        let mut subs = self.subscribers.write().await;
        subs.retain(|s| s.id != subscriber_id);
        Ok(())
    }

    /// Emit an event to all subscribers
    async fn emit_event(&self, event: Event) -> Result<(), FacetError> {
        // Apply filters
        for filter in &self.filters {
            if !self.should_emit(&event, filter) {
                return Ok(()); // Event filtered out
            }
        }

        if self.config.log_events {
            tracing::debug!(event_type = %event.event_type, "Event emitted");
        }

        self.publish(&event).await;

        let subs = self.subscribers.read().await;

        for subscriber in subs.iter().filter(|s| s.active) {
            // Check if subscriber wants this event type
            if let Some(ref types) = subscriber.event_types {
                if !types.contains(&event.event_type) {
                    continue;
                }
            }

            // In real implementation, send to actor
            if self.config.async_emit {
                let event_clone = event.clone();
                let subscriber_id = subscriber.id.clone();
                tokio::spawn(async move {
                    // Send event to subscriber
                    tracing::trace!(
                        subscriber_id = %subscriber_id,
                        event_type = %event_clone.event_type,
                        "Sending event to subscriber async"
                    );
                });
            } else {
                tracing::trace!(
                    subscriber_id = %subscriber.id,
                    event_type = %event.event_type,
                    "Sending event to subscriber"
                );
            }
        }

        Ok(())
    }

    /// Publish `event` on the bus. A failure is logged at debug and never reaches the actor.
    async fn publish(&self, event: &Event) {
        let Some(scope) = &self.scope else {
            // Only an emit before attach reaches here; attach sets the scope or fails.
            return;
        };
        let data = serde_json::to_vec(&event.data).unwrap_or_default();
        if data.len() > MAX_EVENT_DATA_BYTES {
            tracing::debug!(event_type = %event.event_type, bytes = data.len(), "event data too large; not published");
            return;
        }
        let published = ActorEvent {
            event_type: event.event_type.clone(),
            data,
            source_actor_id: self.actor_id.clone(),
            emitted_at: Some(plexspaces_proto::prost_types::Timestamp::from(
                std::time::SystemTime::now(),
            )),
            metadata: bounded_metadata(&event.metadata),
        };
        if let Err(error) = self.bus.publish(scope, &published).await {
            tracing::debug!(event_type = %event.event_type, %error, "event not published");
        }
    }

    fn should_emit(&self, event: &Event, filter: &EventFilter) -> bool {
        match filter {
            EventFilter::TypeFilter(types) => types.contains(&event.event_type),
            EventFilter::PatternFilter(pattern) => event.event_type.contains(pattern),
            EventFilter::Custom(f) => f(event),
        }
    }
}

#[async_trait]
impl Facet for EventEmitterFacet {
    fn facet_type(&self) -> &str {
        "event_emitter"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        // Settings come from the constructor; the attach config only carries the actor's scope.
        self.actor_id = actor_id.to_string();
        let (tenant_id, namespace) =
            crate::capabilities::attach_scope("EventEmitterFacet", &config)?;
        self.scope = Some(RequestContext::new_without_auth(tenant_id, namespace));
        tracing::debug!(actor_id = %actor_id, "Event emitter facet attached to actor");
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        // Clear all subscribers
        self.subscribers.write().await.clear();
        tracing::debug!(actor_id = %actor_id, "Event emitter facet detached from actor");
        Ok(())
    }

    async fn after_method(
        &self,
        method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        // Emit an event after method execution
        // This is where GenEventBehavior functionality is replicated

        // Check if this method should emit an event
        if method.starts_with("event_") || method.ends_with("_completed") {
            let event = Event {
                event_type: format!("method.{}", method),
                data: Value::String(format!("Method {} completed", method)),
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                source: "actor".to_string(), // Would be actual actor ID
                metadata: HashMap::new(),
            };

            self.emit_event(event).await?;
        }

        Ok(InterceptResult::Continue)
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// At most [`MAX_EVENT_METADATA_ENTRIES`] entries, dropping any whose key or value exceeds
/// [`MAX_EVENT_METADATA_BYTES`]; the order is the sorted key order so the result is deterministic.
fn bounded_metadata(metadata: &HashMap<String, String>) -> HashMap<String, String> {
    let mut entries: Vec<_> = metadata
        .iter()
        .filter(|(k, v)| k.len() <= MAX_EVENT_METADATA_BYTES && v.len() <= MAX_EVENT_METADATA_BYTES)
        .collect();
    entries.sort();
    entries
        .into_iter()
        .take(MAX_EVENT_METADATA_ENTRIES)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Migration helper to convert from GenEventBehavior
pub fn migrate_from_gen_event(
    /* gen_event: GenEventBehavior */ bus: Arc<EventBus>,
) -> EventEmitterFacet {
    // This would convert GenEventBehavior handlers to EventEmitterFacet subscribers

    // Migration logic would go here:
    // 1. Extract handlers from GenEventBehavior
    // 2. Convert to EventSubscribers
    // 3. Add to facet

    EventEmitterFacet::new(
        serde_json::json!({}),
        EVENT_EMITTER_FACET_DEFAULT_PRIORITY,
        bus,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_event_emitter_facet() {
        let (mut facet, _bus) = emitter_over_real_bus(serde_json::json!({}));

        // Attach to actor
        facet
            .on_attach("test-actor", attach_config())
            .await
            .unwrap();

        // Add subscriber
        let subscriber = EventSubscriber {
            id: "sub-1".to_string(),
            actor_ref: "subscriber-actor".to_string(),
            event_types: Some(vec!["test.event".to_string()]),
            active: true,
        };

        facet.add_subscriber(subscriber).await.unwrap();

        // Trigger after_method which should emit event
        let result = facet
            .after_method(
                "event_test",
                b"args",
                b"result",
                &std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        assert!(matches!(result, InterceptResult::Continue));
    }

    fn emitter_over_real_bus(config: Value) -> (EventEmitterFacet, Arc<EventBus>) {
        let bus = Arc::new(EventBus::new(Arc::new(
            plexspaces_channel::ChannelServiceImpl::new(),
        )));
        (EventEmitterFacet::new(config, 50, bus.clone()), bus)
    }

    fn attach_config() -> Value {
        serde_json::json!({"_tenant_id": "acme", "_namespace": "ns"})
    }

    async fn emit_completed(facet: &EventEmitterFacet, method: &str) {
        facet
            .after_method(method, b"", b"", &HashMap::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_emitted_event_reaches_a_bus_subscriber_in_the_actors_scope() {
        use futures::StreamExt;
        let (mut facet, bus) = emitter_over_real_bus(serde_json::json!({}));
        facet
            .on_attach("order-1@node", attach_config())
            .await
            .unwrap();
        let scope = RequestContext::new_without_auth("acme".into(), "ns".into());
        let mut events = bus.subscribe::<ActorEvent>(&scope).await.unwrap();

        emit_completed(&facet, "order_completed").await;

        let event = events.next().await.unwrap();
        assert_eq!(event.event_type, "method.order_completed");
        assert_eq!(event.source_actor_id, "order-1@node");
        assert!(event.emitted_at.is_some());
    }

    #[tokio::test]
    async fn another_tenant_does_not_see_the_event() {
        use futures::StreamExt;
        let (mut facet, bus) = emitter_over_real_bus(serde_json::json!({}));
        facet.on_attach("a@node", attach_config()).await.unwrap();
        let other = RequestContext::new_without_auth("other".into(), "ns".into());
        let mut theirs = bus.subscribe::<ActorEvent>(&other).await.unwrap();
        let mine = RequestContext::new_without_auth("acme".into(), "ns".into());
        let mut ours = bus.subscribe::<ActorEvent>(&mine).await.unwrap();

        emit_completed(&facet, "event_one").await;
        assert_eq!(ours.next().await.unwrap().event_type, "method.event_one");

        // The other tenant's own event is the first thing its stream yields.
        let mut theirs_facet = EventEmitterFacet::new(serde_json::json!({}), 50, bus.clone());
        theirs_facet
            .on_attach(
                "b@node",
                serde_json::json!({"_tenant_id": "other", "_namespace": "ns"}),
            )
            .await
            .unwrap();
        emit_completed(&theirs_facet, "event_two").await;
        assert_eq!(theirs.next().await.unwrap().event_type, "method.event_two");
    }

    #[tokio::test]
    async fn a_filter_suppresses_publication() {
        use futures::StreamExt;
        let (mut facet, bus) = emitter_over_real_bus(serde_json::json!({}));
        facet.filters.push(EventFilter::TypeFilter(vec![
            "method.wanted_completed".into()
        ]));
        facet.on_attach("a@node", attach_config()).await.unwrap();
        let scope = RequestContext::new_without_auth("acme".into(), "ns".into());
        let mut events = bus.subscribe::<ActorEvent>(&scope).await.unwrap();

        emit_completed(&facet, "unwanted_completed").await;
        emit_completed(&facet, "wanted_completed").await;

        assert_eq!(
            events.next().await.unwrap().event_type,
            "method.wanted_completed"
        );
    }

    #[tokio::test]
    async fn attaching_with_a_bus_needs_the_actors_scope() {
        let (mut facet, _bus) = emitter_over_real_bus(serde_json::json!({}));
        assert!(matches!(
            facet.on_attach("a@node", Value::Null).await,
            Err(FacetError::InvalidConfig(_))
        ));
    }

    #[test]
    fn published_metadata_is_bounded() {
        let mut metadata: HashMap<String, String> = (0..40)
            .map(|i| (format!("k{i:02}"), "v".to_string()))
            .collect();
        metadata.insert("long".into(), "x".repeat(MAX_EVENT_METADATA_BYTES + 1));
        let bounded = bounded_metadata(&metadata);
        assert_eq!(bounded.len(), MAX_EVENT_METADATA_ENTRIES);
        assert!(!bounded.contains_key("long"));
        assert!(
            bounded.contains_key("k00") && !bounded.contains_key("k39"),
            "sorted, deterministic"
        );
    }

    #[tokio::test]
    async fn test_max_subscribers() {
        let config_value = serde_json::json!({
            "max_subscribers": 2,
        });
        let (facet, _bus) = emitter_over_real_bus(config_value);

        // Add first subscriber
        facet
            .add_subscriber(EventSubscriber {
                id: "sub-1".to_string(),
                actor_ref: "actor-1".to_string(),
                event_types: None,
                active: true,
            })
            .await
            .unwrap();

        // Add second subscriber
        facet
            .add_subscriber(EventSubscriber {
                id: "sub-2".to_string(),
                actor_ref: "actor-2".to_string(),
                event_types: None,
                active: true,
            })
            .await
            .unwrap();

        // Third should fail
        let result = facet
            .add_subscriber(EventSubscriber {
                id: "sub-3".to_string(),
                actor_ref: "actor-3".to_string(),
                event_types: None,
                active: true,
            })
            .await;

        assert!(matches!(
            result,
            Err(FacetError::InvalidConfig(m)) if m == "Maximum subscribers (2) reached"
        ));
    }
}
