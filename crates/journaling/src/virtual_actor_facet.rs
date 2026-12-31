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

//! Orleans-style virtual actors: always addressable, not always in memory.
//!
//! The facet only tracks lifecycle state; the node performs the activation and
//! deactivation. Idle time is measured on the monotonic clock so wall-clock steps never
//! deactivate an actor early or keep it alive.
//!
//! Flow:
//! ```text
//! 1. Actor with VirtualActorFacet is created (virtual, not in memory)
//! 2. First message arrives -> triggers activation
//! 3. Actor loads into memory, processes pending messages
//! 4. After idle_timeout -> deactivates (removes from memory)
//! 5. Next message -> reactivates
//! ```
//!
//! ```rust,no_run
//! use plexspaces_journaling::VirtualActorFacet;
//! use plexspaces_facet::Facet;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = serde_json::json!({
//!     "idle_timeout": "5m",
//!     "activation_strategy": "lazy"
//! });
//!
//! let mut facet = VirtualActorFacet::new(config.clone(), 100)?;
//! facet.on_attach("user-123", config).await?;
//! # Ok(())
//! # }
//! ```

use crate::tenant_scope::TenantScope;
use async_trait::async_trait;
use plexspaces_common::virtual_actor_config::{
    DEFAULT_ACTIVATION_STRATEGY, DEFAULT_IDLE_TIMEOUT_SECONDS,
};
use plexspaces_common::{from_config_str, parse_duration, ActivationStrategy};
use plexspaces_facet::VirtualActorLifecycleFacet as VirtualActorLifecycleFacetTrait;
use plexspaces_facet::VirtualActorLifecycleState;
use plexspaces_facet::{
    priority_from_config, ExitReason, Facet, FacetError, FacetFactory, FacetMetadata,
};
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// Default priority for VirtualActorFacet
pub const VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY: i32 = 100;

/// Mutable lifecycle bookkeeping, always accessed under a short synchronous lock.
#[derive(Debug, Default)]
struct Lifecycle {
    last_activated: Option<Instant>,
    activation_count: u32,
}

/// Counters resolved once per attach, so notification handlers never build labels.
struct Counters {
    exit: metrics::Counter,
    down: metrics::Counter,
}

impl std::fmt::Debug for Counters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Counters").finish_non_exhaustive()
    }
}

impl Counters {
    fn new(scope: &TenantScope) -> Self {
        Self {
            exit: scope.counter("plexspaces_journaling_virtual_actor_exit_total"),
            down: scope.counter("plexspaces_journaling_virtual_actor_down_total"),
        }
    }
}

/// Virtual actor lifecycle (Orleans-inspired): always addressable, activated on demand.
///
/// Lifecycle state sits behind one `std::sync::Mutex` that is never held across an `.await`.
#[derive(Debug)]
pub struct VirtualActorFacet {
    /// Shared by the instances of an actor type that carry the same config (see
    /// [`VirtualActorFacet::with_shared_config`]).
    config: Arc<Value>,
    priority: i32,
    actor_id: Option<String>,
    idle_timeout: Duration,
    activation_strategy: ActivationStrategy,
    lifecycle: Mutex<Lifecycle>,
    counters: Counters,
}

impl VirtualActorFacet {
    /// Create the facet from config (`idle_timeout`, `activation_strategy`).
    ///
    /// Errors with `FacetError::InvalidConfig` when `idle_timeout` is present but not a duration
    /// such as `"30s"`, `"5m"` or `"1h"`; a misconfigured timeout must not silently become the
    /// default.
    pub fn new(config: Value, priority: i32) -> Result<Self, FacetError> {
        Self::with_shared_config(Arc::new(config), priority)
    }

    /// Like [`Self::new`] for a config that other facets of the same actor type share, so a
    /// million passivated actors hold one copy of it instead of one each.
    pub fn with_shared_config(config: Arc<Value>, priority: i32) -> Result<Self, FacetError> {
        let idle_timeout = match config.get("idle_timeout") {
            None | Some(Value::Null) => Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECONDS),
            Some(Value::String(text)) => parse_duration(text).map_err(|e| {
                FacetError::InvalidConfig(format!("virtual_actor.idle_timeout: {e}"))
            })?,
            Some(other) => {
                return Err(FacetError::InvalidConfig(format!(
                    "virtual_actor.idle_timeout must be a string such as \"5m\", got {other}"
                )))
            }
        };

        let activation_strategy = config
            .get("activation_strategy")
            .and_then(|v| v.as_str())
            .map(from_config_str)
            .unwrap_or(DEFAULT_ACTIVATION_STRATEGY);

        Ok(VirtualActorFacet {
            counters: Counters::new(&TenantScope::default()),
            config,
            priority,
            actor_id: None,
            idle_timeout,
            activation_strategy,
            lifecycle: Mutex::new(Lifecycle::default()),
        })
    }

    fn lifecycle(&self) -> MutexGuard<'_, Lifecycle> {
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Wall-clock time corresponding to a monotonic instant in the past.
fn wall_clock_at(instant: Instant) -> SystemTime {
    SystemTime::now()
        .checked_sub(instant.elapsed())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

#[async_trait]
impl VirtualActorLifecycleFacetTrait for VirtualActorFacet {
    async fn get_activation_strategy(&self) -> ActivationStrategy {
        self.activation_strategy.clone()
    }

    async fn get_lifecycle_state(&self) -> VirtualActorLifecycleState {
        let lifecycle = self.lifecycle();
        VirtualActorLifecycleState {
            last_activated: lifecycle.last_activated.map(wall_clock_at),
            activation_count: lifecycle.activation_count,
            idle_timeout: self.idle_timeout,
        }
    }

    async fn should_activate(&self) -> bool {
        let lifecycle = self.lifecycle();
        lifecycle.last_activated.is_none()
    }

    async fn mark_activated(&self) {
        let mut lifecycle = self.lifecycle();
        lifecycle.last_activated = Some(Instant::now());
        lifecycle.activation_count += 1;
    }

    async fn mark_deactivated(&self) {
        self.lifecycle().last_activated = None;
    }
}

/// Converts a `VirtualActorFacet` to `Box<dyn VirtualActorLifecycleFacet>` for
/// `VirtualActorManager::register()`.
pub fn virtual_actor_facet_to_lifecycle_facet(
    facet: VirtualActorFacet,
) -> Box<dyn plexspaces_facet::VirtualActorLifecycleFacet> {
    Box::new(facet)
}

#[async_trait]
impl Facet for VirtualActorFacet {
    fn facet_type(&self) -> &str {
        "virtual_actor"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        self.actor_id = Some(actor_id.to_string());
        self.counters = Counters::new(&TenantScope::from_attach_config(&config));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.actor_id = None;
        Ok(())
    }

    /// Clears activation state when the actor receives an EXIT signal from a linked
    /// actor, so the node deactivates it before termination. Only called when
    /// `ActorContext.trap_exit = true`.
    async fn on_exit(
        &mut self,
        actor_id: &str,
        _from: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        self.mark_deactivated().await;
        self.counters.exit.increment(1);
        tracing::info!(actor_id = %actor_id, "VirtualActorFacet marked for deactivation on EXIT signal");
        Ok(())
    }

    /// DOWN notifications are informational; the lifecycle is actor-specific, so only
    /// a counter is recorded.
    async fn on_down(
        &mut self,
        _actor_id: &str,
        _monitored_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        self.counters.down.increment(1);
        Ok(())
    }

    fn get_config(&self) -> Value {
        Value::clone(&self.config)
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// Creates `VirtualActorFacet`s from facet config.
pub struct VirtualActorFacetFactory;

#[async_trait]
impl FacetFactory for VirtualActorFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY)?;
        Ok(Box::new(VirtualActorFacet::new(config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "virtual_actor".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_virtual_actor_facet_creation() {
        let config = serde_json::json!({
            "idle_timeout": "5m",
            "activation_strategy": "lazy"
        });

        let facet = VirtualActorFacet::new(config, 100).unwrap();
        assert_eq!(facet.facet_type(), "virtual_actor");

        let state = facet.get_lifecycle_state().await;
        assert_eq!(state.activation_count, 0);
        assert_eq!(state.idle_timeout, Duration::from_secs(300));
    }

    #[tokio::test]
    async fn test_virtual_actor_facet_attach() {
        let config = serde_json::json!({
            "idle_timeout": "10m",
            "activation_strategy": "eager"
        });

        let mut facet = VirtualActorFacet::new(config.clone(), 100).unwrap();
        let attach_config = serde_json::json!({"_tenant_id": "t1", "_namespace": "ns1"});
        facet.on_attach("actor-123", attach_config).await.unwrap();

        let state = facet.get_lifecycle_state().await;
        assert_eq!(state.idle_timeout, Duration::from_secs(600));
    }

    #[tokio::test]
    async fn test_should_activate() {
        let facet = VirtualActorFacet::new(serde_json::json!({}), 100).unwrap();
        assert!(facet.should_activate().await);

        facet.mark_activated().await;
        assert!(!facet.should_activate().await);
    }

    #[tokio::test]
    async fn test_activation_count() {
        let facet = VirtualActorFacet::new(serde_json::json!({}), 100).unwrap();
        assert_eq!(facet.get_lifecycle_state().await.activation_count, 0);

        facet.mark_activated().await;
        assert_eq!(facet.get_lifecycle_state().await.activation_count, 1);

        facet.mark_deactivated().await;
        facet.mark_activated().await;
        assert_eq!(facet.get_lifecycle_state().await.activation_count, 2);
    }

    #[tokio::test]
    async fn test_exit_clears_activation_state() {
        let mut facet = VirtualActorFacet::new(serde_json::json!({}), 100).unwrap();
        facet.mark_activated().await;

        facet
            .on_exit("actor-1", "peer", &ExitReason::Normal)
            .await
            .unwrap();

        let state = facet.get_lifecycle_state().await;
        assert!(state.last_activated.is_none());
        assert!(facet.should_activate().await);
    }

    #[tokio::test]
    async fn test_down_is_informational() {
        let mut facet = VirtualActorFacet::new(serde_json::json!({}), 100).unwrap();
        facet.mark_activated().await;
        facet
            .on_down("actor-1", "peer", &ExitReason::Normal)
            .await
            .unwrap();
        assert!(!facet.should_activate().await);
    }

    #[tokio::test]
    async fn test_activation_strategy_from_config() {
        let facet =
            VirtualActorFacet::new(serde_json::json!({"activation_strategy": "eager"}), 1).unwrap();
        assert_eq!(
            facet.get_activation_strategy().await,
            from_config_str("eager")
        );
    }

    #[test]
    fn test_invalid_idle_timeout_fails_loudly() {
        for bad in [
            serde_json::json!({"idle_timeout": "soon"}),
            serde_json::json!({"idle_timeout": "5"}),
            serde_json::json!({"idle_timeout": 300}),
            serde_json::json!({"idle_timeout": "18446744073709551615h"}),
        ] {
            assert!(
                matches!(
                    VirtualActorFacet::new(bad.clone(), 100),
                    Err(FacetError::InvalidConfig(_))
                ),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn test_factory_rejects_invalid_idle_timeout_and_priority() {
        let bad_timeout = VirtualActorFacetFactory
            .create(serde_json::json!({"idle_timeout": "later"}))
            .await;
        assert!(matches!(bad_timeout, Err(FacetError::InvalidConfig(_))));
        let bad_priority = VirtualActorFacetFactory
            .create(serde_json::json!({"priority": 4294967296i64}))
            .await;
        assert!(matches!(bad_priority, Err(FacetError::InvalidConfig(_))));
    }

    #[tokio::test]
    async fn test_mark_deactivated_clears_lifecycle_timestamps() {
        let facet = VirtualActorFacet::new(serde_json::json!({}), 100).unwrap();
        facet.mark_activated().await;

        facet.mark_deactivated().await;

        let state = facet.get_lifecycle_state().await;
        assert!(state.last_activated.is_none());
        assert!(facet.should_activate().await);
        assert_eq!(state.activation_count, 1);
    }

    #[tokio::test]
    async fn test_factory_uses_config_priority_and_default() {
        let facet = VirtualActorFacetFactory
            .create(serde_json::json!({"priority": 150, "idle_timeout": "5m"}))
            .await
            .unwrap();
        assert_eq!(facet.facet_type(), "virtual_actor");
        assert_eq!(facet.get_priority(), 150);

        let facet = VirtualActorFacetFactory
            .create(serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(facet.get_priority(), VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY);

        let metadata = VirtualActorFacetFactory.metadata();
        assert_eq!(metadata.facet_type, "virtual_actor");
        assert_eq!(metadata.priority, VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY);
    }

    #[test]
    fn a_shared_config_is_held_once_and_read_back_whole() {
        let config = Arc::new(serde_json::json!({"idle_timeout": "30s", "activation_strategy": "eager"}));
        let first = VirtualActorFacet::with_shared_config(Arc::clone(&config), 100).unwrap();
        let second = VirtualActorFacet::with_shared_config(Arc::clone(&config), 100).unwrap();
        assert_eq!(Arc::strong_count(&config), 3);
        assert_eq!(first.get_config(), *config);
        assert_eq!(second.get_config(), *config);
    }
}
