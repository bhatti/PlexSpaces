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

//! Lifecycle Event Observability Example
//!
//! ## Purpose
//! Demonstrates the JavaNOW-inspired channel/subscriber pattern for actor lifecycle
//! event notification. Shows how observability backends (Prometheus, StatsD,
//! OpenTelemetry) can subscribe to and process lifecycle events for metrics collection.
//!
//! ## Architecture
//! ```
//! Node (Publisher)
//!   |
//!   |-- Lifecycle Events -->|
//!   |                       |
//!   |                       +--> Prometheus Exporter (metrics::counter!)
//!   |                       |
//!   |                       +--> StatsD Forwarder (UDP batching)
//!   |                       |
//!   |                       +--> OpenTelemetry (distributed tracing)
//! ```
//!
//! ## Usage
//! ```bash
//! cargo run --example lifecycle_metrics
//! ```
//!
//! ## Scope and delivery
//! A subscription receives the lifecycle events of the tenant it subscribed with (the system
//! scope receives every tenant's). Its queue is bounded: a subscriber that falls behind misses
//! events instead of slowing the actors, and a node serves a limited number of subscriptions.
//!
//! ## Expected Output
//! ```
//! [Prometheus Exporter] Actor spawned: worker-1//worker::default@node1
//! [Prometheus Exporter] Actor spawned: worker-2//worker::default@node1
//! [Prometheus Exporter] Actor spawned: worker-3//worker::default@node1
//!
//! Final Metrics:
//! - Actors spawned: 3
//! ```

use plexspaces_actor::behavior::MockBehavior;
use plexspaces_actor::RequestContextExt;
use plexspaces_node::NodeBuilder;
use plexspaces_proto::ActorLifecycleEvent;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// Prometheus-style metrics exporter (simplified)
///
/// In a real system, this would use the `metrics` crate or Prometheus client library
/// to export metrics via HTTP /metrics endpoint.
struct PrometheusExporter {
    actor_spawn_total: Arc<AtomicU64>,
    actor_terminated_total: Arc<AtomicU64>,
    actor_failed_total: Arc<AtomicU64>,
}

impl PrometheusExporter {
    fn new() -> Self {
        Self {
            actor_spawn_total: Arc::new(AtomicU64::new(0)),
            actor_terminated_total: Arc::new(AtomicU64::new(0)),
            actor_failed_total: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Process lifecycle events and convert to metrics
    ///
    /// ## Real-World Equivalent
    /// ```ignore
    /// metrics::counter!("plexspaces_actor_spawn_total", "node_id" => &node_id).increment(1);
    /// metrics::gauge!("plexspaces_actor_active").set(active_count as f64);
    /// metrics::counter!("plexspaces_actor_error_total", "reason" => &error).increment(1);
    /// ```
    ///
    /// Reports on `created_seen` once `expected_created` actors were seen created, and keeps
    /// processing until the subscription ends.
    async fn process_events(
        &self,
        mut event_rx: mpsc::Receiver<ActorLifecycleEvent>,
        expected_created: u64,
        created_seen: oneshot::Sender<()>,
    ) {
        use plexspaces_proto::actor_lifecycle_event::EventType;

        let mut created_seen = Some(created_seen);
        while let Some(event) = event_rx.recv().await {
            match event.event_type {
                Some(EventType::Created(_)) => {
                    // Actor spawned - increment counter
                    let spawned = self.actor_spawn_total.fetch_add(1, Ordering::Relaxed) + 1;
                    println!("[Prometheus Exporter] Actor spawned: {}", event.actor_id);
                    if spawned == expected_created {
                        if let Some(signal) = created_seen.take() {
                            let _ = signal.send(());
                        }
                    }
                }
                Some(EventType::Terminated(terminated)) => {
                    // Actor terminated - increment counter
                    self.actor_terminated_total.fetch_add(1, Ordering::Relaxed);
                    println!(
                        "[Prometheus Exporter] Actor terminated: {} (reason: {})",
                        event.actor_id, terminated.reason
                    );
                }
                Some(EventType::Failed(failed)) => {
                    // Actor failed - increment error counter
                    self.actor_failed_total.fetch_add(1, Ordering::Relaxed);
                    println!(
                        "[Prometheus Exporter] Actor failed: {} (error: {})",
                        event.actor_id, failed.error
                    );
                }
                _ => {
                    // Other lifecycle events (Activated, Deactivating, etc.)
                    // Could be used for additional metrics or tracing
                }
            }
        }
    }

    fn print_metrics(&self) {
        println!("\n=== Final Metrics (Prometheus Format) ===");
        println!(
            "plexspaces_actor_spawn_total: {}",
            self.actor_spawn_total.load(Ordering::Relaxed)
        );
        println!(
            "plexspaces_actor_terminated_total: {}",
            self.actor_terminated_total.load(Ordering::Relaxed)
        );
        println!(
            "plexspaces_actor_failed_total: {}",
            self.actor_failed_total.load(Ordering::Relaxed)
        );
        println!(
            "plexspaces_actor_active: {}",
            self.actor_spawn_total.load(Ordering::Relaxed) as i64
                - self.actor_terminated_total.load(Ordering::Relaxed) as i64
        );
        println!("=========================================\n");
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    println!("PlexSpaces Lifecycle Event Observability Example\n");
    println!("This example demonstrates JavaNOW-inspired pub/sub for actor lifecycle events.\n");

    // Create node using NodeBuilder
    let node = Arc::new(NodeBuilder::new("node1").build().await);

    // Create Prometheus exporter
    let prometheus = Arc::new(PrometheusExporter::new());

    // The tenant the example's actors belong to; its subscription sees only this tenant's events.
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "demo-tenant".to_string(),
        "demo".to_string(),
    );

    // Subscribe the Prometheus exporter to the lifecycle events of the tenant
    let subscription = node.subscribe_lifecycle_events(&ctx).await?;
    let subscription_id = subscription.id;
    let event_rx = subscription.events;

    // Spawn background task to process events
    const WORKERS: u64 = 3;
    let (created_tx, created_rx) = oneshot::channel();
    let prometheus_clone = prometheus.clone();
    let metrics_handle = tokio::spawn(async move {
        prometheus_clone
            .process_events(event_rx, WORKERS, created_tx)
            .await;
    });

    // Spawn several actors
    println!("Spawning {WORKERS} worker actors...\n");

    use plexspaces_actor::ActorBuilder;
    let mut actors = Vec::new();
    for i in 1..=WORKERS {
        let actor_ref = ActorBuilder::new(Box::new(MockBehavior::new()))
            .with_name(format!("worker-{}", i))
            .spawn(&ctx, node.service_locator().clone())
            .await
            .map_err(|e| format!("Failed to spawn actor: {}", e))?;
        actors.push(actor_ref);
    }

    // The exporter signals once it has seen every creation
    created_rx.await?;

    // Print final metrics
    prometheus.print_metrics();

    // Unsubscribing closes the event stream, which ends the exporter task
    node.unsubscribe_lifecycle_events(subscription_id).await?;
    metrics_handle.await?;

    println!("Example completed successfully!");

    Ok(())
}
