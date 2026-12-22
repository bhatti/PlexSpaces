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

//! `ChildSpec`: what a supervisor needs to start, restart and stop one child.
//!
//! It wraps the proto `ChildSpec` (the serializable data: role, restart policy, shutdown
//! timeout, facets) and adds two Rust-only fields: the resolved `actor_id` and the `start_fn`
//! closure the supervisor calls on every (re)start. Supervisors in `supervisor` consume it.

use crate::ActorInstance;
use crate::{ActorError, ActorId, ActorIdError, SupervisorError};
use plexspaces_proto::supervision::v1::ChildSpec as ProtoChildSpec;
pub use plexspaces_proto::supervision::v1::RestartPolicy as ProtoRestartPolicy;
use std::sync::Arc;
use std::time::Duration;

/// A boxed, sendable future (what `StartFn` returns).
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One supervised child: proto data plus the code that starts it. Read data fields through
/// `spec.proto` (for example `spec.proto.restart`).
#[derive(Clone)]
pub struct ChildSpec {
    /// Canonical id of the child, built from `proto.actor_identity` + namespace + node.
    pub actor_id: ActorId,

    /// The serializable part of the spec.
    pub proto: ProtoChildSpec,

    /// Starts the child; called again on every restart.
    pub start_fn: StartFn,
}

impl ChildSpec {
    /// Role of this child: "worker" for leaf actors, "supervisor" for nested supervisors.
    pub fn role(&self) -> &str {
        &self.proto.role
    }

    /// Restart policy; an unknown value reads as `Permanent`.
    pub fn restart_policy(&self) -> ProtoRestartPolicy {
        ProtoRestartPolicy::try_from(self.proto.restart)
            .unwrap_or(ProtoRestartPolicy::RestartPolicyPermanent)
    }

    /// Shutdown timeout derived from proto duration field: `None` is "infinity" (the supervisor's
    /// default), zero is a brutal kill, anything above the shutdown maximum is clamped to it.
    ///
    /// # Errors
    /// [`SupervisorError::ConfigError`] when the declared timeout is negative or invalid;
    /// `add_child` rejects such a spec, so a running child's timeout is always valid.
    pub fn shutdown_timeout(&self) -> Result<Option<Duration>, SupervisorError> {
        self.proto
            .shutdown_timeout
            .as_ref()
            .map(|d| {
                plexspaces_common::release_config::shutdown_limit(d).map_err(|e| {
                    SupervisorError::ConfigError(format!("child {}: {e}", self.actor_id))
                })
            })
            .transpose()
    }
}

impl ChildSpec {
    /// The validated shutdown timeout in milliseconds, as the stop path uses it. A spec that
    /// reached a supervisor was validated by `add_child`, so an invalid one reads as unset.
    pub(crate) fn shutdown_timeout_ms(&self) -> Option<u64> {
        let timeout = self.shutdown_timeout().ok().flatten()?;
        Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Async function that starts a child; the supervisor calls it on the first start and each restart.
pub type StartFn =
    Arc<dyn Fn() -> BoxFuture<'static, Result<StartedChild, ActorError>> + Send + Sync>;

/// What a `StartFn` produced.
pub enum StartedChild {
    /// A plain actor.
    Worker {
        /// The actor instance that was started (boxed: far larger than the supervisor variant).
        actor: Box<ActorInstance>,
    },
    /// A nested supervisor.
    Supervisor {
        /// The supervisor that was started.
        supervisor: crate::Supervisor,
    },
}

/// How long a supervisor waits for a child to stop gracefully (Erlang `shutdown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSpec {
    /// Abort the child immediately without waiting for graceful shutdown.
    BrutalKill,
    /// Wait up to `Duration` for graceful shutdown, then abort.
    Timeout(Duration),
    /// Wait indefinitely for graceful shutdown (used for supervisor children).
    Infinity,
}

impl ChildSpec {
    /// A worker child with the `Permanent` restart policy.
    pub fn worker(child_actor_id: ActorId, start_fn: StartFn) -> Self {
        Self {
            actor_id: child_actor_id.clone(),
            proto: ProtoChildSpec {
                actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: child_actor_id.name().to_string(),
                    actor_type: child_actor_id.actor_type().to_string(),
                }),
                role: "worker".to_string(),
                restart: ProtoRestartPolicy::RestartPolicyPermanent as i32,
                ..Default::default()
            },
            start_fn,
        }
    }

    /// Worker with a synchronous factory (common in tests).
    pub fn worker_sync(
        child_actor_id: ActorId,
        sync_factory: Arc<dyn Fn() -> Result<ActorInstance, ActorError> + Send + Sync>,
    ) -> Self {
        let start_fn: StartFn = Arc::new(move || {
            let factory = sync_factory.clone();
            Box::pin(async move {
                let actor = factory()?;
                Ok(StartedChild::Worker {
                    actor: Box::new(actor),
                })
            })
        });
        Self::worker(child_actor_id, start_fn)
    }

    /// A nested-supervisor child.
    pub fn supervisor(supervisor_actor_id: ActorId, start_fn: StartFn) -> Self {
        Self {
            actor_id: supervisor_actor_id.clone(),
            proto: ProtoChildSpec {
                actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                    name: supervisor_actor_id.name().to_string(),
                    actor_type: supervisor_actor_id.actor_type().to_string(),
                }),
                role: "supervisor".to_string(),
                restart: ProtoRestartPolicy::RestartPolicyPermanent as i32,
                shutdown_timeout: None, // Infinity for supervisors
                ..Default::default()
            },
            start_fn,
        }
    }

    /// Sets the restart policy.
    pub fn with_restart(mut self, policy: ProtoRestartPolicy) -> Self {
        self.proto.restart = policy as i32;
        self
    }

    /// Sets the shutdown timeout.
    pub fn with_shutdown(mut self, shutdown: ShutdownSpec) -> Self {
        self.proto.shutdown_timeout = match shutdown {
            ShutdownSpec::BrutalKill => Some(prost_types::Duration {
                seconds: 0,
                nanos: 0,
            }),
            ShutdownSpec::Timeout(d) => Some(prost_types::Duration {
                seconds: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                nanos: i32::try_from(d.subsec_nanos()).unwrap_or(i32::MAX),
            }),
            ShutdownSpec::Infinity => None,
        };
        self
    }

    /// Adds one metadata entry.
    pub fn with_metadata(mut self, key: String, value: String) -> Self {
        self.proto.metadata.insert(key, value);
        self
    }

    /// Adds a facet.
    pub fn with_facet(mut self, facet: plexspaces_proto::common::v1::Facet) -> Self {
        self.proto.facets.push(facet);
        self
    }

    /// Adds several facets.
    pub fn with_facets(mut self, facets: Vec<plexspaces_proto::common::v1::Facet>) -> Self {
        self.proto.facets.extend(facets);
        self
    }

    /// The serializable part (no `start_fn`).
    pub fn to_proto(&self) -> &ProtoChildSpec {
        &self.proto
    }

    /// Builds a spec from proto data; `namespace` and `node_id` complete the actor id.
    ///
    /// # Errors
    /// `actor_identity` is missing or does not form a valid id.
    pub fn from_proto(
        proto: ProtoChildSpec,
        start_fn: StartFn,
        namespace: &str,
        node_id: &str,
    ) -> Result<Self, ActorIdError> {
        let identity = proto
            .actor_identity
            .as_ref()
            .ok_or(ActorIdError::MissingField("actor_identity"))?;
        let actor_id = ActorId::from_actor_identity(identity, namespace, node_id)?;
        Ok(Self {
            actor_id,
            proto,
            start_fn,
        })
    }
}

impl ShutdownSpec {
    /// Converts an `Option<Duration>` to a `ShutdownSpec`.
    ///
    /// - `None` → `Infinity`
    /// - `Some(Duration::ZERO)` → `BrutalKill`
    /// - `Some(d)` → `Timeout(d)`
    pub fn from_duration(timeout: Option<Duration>) -> Self {
        match timeout {
            None => ShutdownSpec::Infinity,
            Some(d) if d.is_zero() => ShutdownSpec::BrutalKill,
            Some(d) => ShutdownSpec::Timeout(d),
        }
    }

    /// Converts back to an `Option<Duration>`.
    pub fn to_duration(&self) -> Option<Duration> {
        match self {
            ShutdownSpec::BrutalKill => Some(Duration::ZERO),
            ShutdownSpec::Timeout(d) => Some(*d),
            ShutdownSpec::Infinity => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_worker_actor_id() -> ActorId {
        ActorId::new("worker1", "worker", "default", "node1").expect("valid test id")
    }

    #[tokio::test]
    async fn test_child_spec_worker_creation() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let spec = ChildSpec::worker(test_worker_actor_id(), start_fn);

        assert_eq!(spec.actor_id.name(), "worker1");
        assert_eq!(spec.actor_id.actor_type(), "worker");
        assert_eq!(
            spec.restart_policy(),
            ProtoRestartPolicy::RestartPolicyPermanent
        );
        assert_eq!(spec.role(), "worker");
        assert_eq!(
            spec.shutdown_timeout().unwrap(),
            None,
            "unset: the supervisor applies its maximum"
        );
    }

    #[tokio::test]
    async fn test_child_spec_supervisor_creation() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let sid =
            ActorId::new("db-supervisor", "supervisor", "default", "node1").expect("valid test id");
        let spec = ChildSpec::supervisor(sid, start_fn);

        assert_eq!(spec.actor_id.name(), "db-supervisor");
        assert_eq!(spec.role(), "supervisor");
        assert!(spec.proto.shutdown_timeout.is_none()); // Infinity for supervisors
    }

    #[tokio::test]
    async fn test_child_spec_with_restart() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let spec = ChildSpec::worker(test_worker_actor_id(), start_fn)
            .with_restart(ProtoRestartPolicy::RestartPolicyTemporary);

        assert_eq!(
            spec.restart_policy(),
            ProtoRestartPolicy::RestartPolicyTemporary
        );
    }

    #[tokio::test]
    async fn test_child_spec_with_shutdown() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let spec = ChildSpec::worker(test_worker_actor_id(), start_fn)
            .with_shutdown(ShutdownSpec::BrutalKill);
        assert_eq!(spec.shutdown_timeout().unwrap(), Some(Duration::ZERO));

        let spec2 = spec.with_shutdown(ShutdownSpec::Infinity);
        assert_eq!(spec2.shutdown_timeout().unwrap(), None);

        let spec3 = spec2.with_shutdown(ShutdownSpec::Timeout(Duration::from_secs(10)));
        assert_eq!(
            spec3.shutdown_timeout().unwrap(),
            Some(Duration::from_secs(10))
        );
    }

    fn worker_declaring(timeout: prost_types::Duration) -> ChildSpec {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));
        let mut spec = ChildSpec::worker(test_worker_actor_id(), start_fn);
        spec.proto.shutdown_timeout = Some(timeout);
        spec
    }

    #[tokio::test]
    async fn a_negative_or_invalid_declared_timeout_is_a_config_error() {
        for (seconds, nanos) in [(-1, 0), (-1, 5), (i64::MIN, 0)] {
            let spec = worker_declaring(prost_types::Duration { seconds, nanos });
            let error = spec.shutdown_timeout().unwrap_err();
            assert!(
                matches!(&error, SupervisorError::ConfigError(text) if text.contains("negative or invalid")),
                "{seconds} {nanos}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn a_huge_declared_timeout_is_clamped_and_zero_stays_a_brutal_kill() {
        let max =
            Duration::from_secs(plexspaces_common::release_config::MAX_SHUTDOWN_TIMEOUT_SECONDS);
        for seconds in [1 << 61, i64::MAX] {
            let spec = worker_declaring(prost_types::Duration {
                seconds,
                nanos: 999_999_999,
            });
            assert_eq!(spec.shutdown_timeout().unwrap(), Some(max));
        }
        let zero = worker_declaring(prost_types::Duration {
            seconds: 0,
            nanos: 0,
        });
        assert_eq!(zero.shutdown_timeout().unwrap(), Some(Duration::ZERO));
        let huge = ChildSpec::worker_sync(
            test_worker_actor_id(),
            Arc::new(|| Err(ActorError::InvalidState("t".into()))),
        )
        .with_shutdown(ShutdownSpec::Timeout(Duration::MAX));
        assert_eq!(huge.shutdown_timeout().unwrap(), Some(max));
    }

    #[tokio::test]
    async fn test_restart_policy_in_child_spec() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));
        let spec = ChildSpec::worker(test_worker_actor_id(), start_fn)
            .with_restart(ProtoRestartPolicy::RestartPolicyTransient);
        assert_eq!(
            spec.restart_policy(),
            ProtoRestartPolicy::RestartPolicyTransient
        );

        let proto = spec.to_proto();
        assert_eq!(
            proto.restart,
            ProtoRestartPolicy::RestartPolicyTransient as i32
        );
    }

    #[tokio::test]
    async fn test_child_role_values() {
        let spec_worker = ChildSpec::worker(
            test_worker_actor_id(),
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) })),
        );
        assert_eq!(spec_worker.role(), "worker");

        let sid = ActorId::new("sup", "supervisor", "default", "node1").expect("valid");
        let spec_sup = ChildSpec::supervisor(
            sid,
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) })),
        );
        assert_eq!(spec_sup.role(), "supervisor");
    }

    #[tokio::test]
    async fn test_shutdown_spec_conversion() {
        assert_eq!(
            ShutdownSpec::from_duration(Some(Duration::ZERO)),
            ShutdownSpec::BrutalKill
        );
        assert_eq!(ShutdownSpec::from_duration(None), ShutdownSpec::Infinity);
        assert_eq!(
            ShutdownSpec::from_duration(Some(Duration::from_secs(5))),
            ShutdownSpec::Timeout(Duration::from_secs(5))
        );

        assert_eq!(ShutdownSpec::BrutalKill.to_duration(), Some(Duration::ZERO));
        assert_eq!(ShutdownSpec::Infinity.to_duration(), None);
        assert_eq!(
            ShutdownSpec::Timeout(Duration::from_secs(10)).to_duration(),
            Some(Duration::from_secs(10))
        );
    }

    #[tokio::test]
    async fn test_child_spec_to_proto() {
        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let spec = ChildSpec::worker(test_worker_actor_id(), start_fn)
            .with_restart(ProtoRestartPolicy::RestartPolicyTransient)
            .with_shutdown(ShutdownSpec::Timeout(Duration::from_secs(10)))
            .with_metadata("start_module".to_string(), "my_module".to_string());

        let proto = spec.to_proto();

        let id = proto.actor_identity.as_ref().expect("identity set");
        assert_eq!(id.name, "worker1");
        assert_eq!(id.actor_type, "worker");
        assert_eq!(
            proto.restart,
            ProtoRestartPolicy::RestartPolicyTransient as i32
        );
        assert_eq!(proto.role, "worker");
        assert!(proto.shutdown_timeout.is_some());
        assert_eq!(proto.shutdown_timeout.as_ref().unwrap().seconds, 10);
        assert_eq!(
            proto.metadata.get("start_module"),
            Some(&"my_module".to_string())
        );
    }

    #[tokio::test]
    async fn test_child_spec_from_proto() {
        use std::collections::HashMap;

        let proto = ProtoChildSpec {
            restart: ProtoRestartPolicy::RestartPolicyTransient as i32,
            shutdown_timeout: Some(prost_types::Duration {
                seconds: 10,
                nanos: 0,
            }),
            role: "worker".to_string(),
            metadata: {
                let mut m = HashMap::new();
                m.insert("start_module".to_string(), "my_module".to_string());
                m
            },
            facets: Vec::new(),
            actor_identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: "worker1".to_string(),
                actor_type: "worker".to_string(),
            }),
            ..Default::default()
        };

        let start_fn: StartFn =
            Arc::new(|| Box::pin(async move { Err(ActorError::InvalidState("test".to_string())) }));

        let spec = ChildSpec::from_proto(proto, start_fn, "default", "node1").expect("from_proto");

        assert_eq!(spec.actor_id.name(), "worker1");
        assert_eq!(spec.actor_id.actor_type(), "worker");
        assert_eq!(
            spec.restart_policy(),
            ProtoRestartPolicy::RestartPolicyTransient
        );
        assert_eq!(spec.role(), "worker");
        assert_eq!(
            spec.shutdown_timeout().unwrap(),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            spec.proto.metadata.get("start_module"),
            Some(&"my_module".to_string())
        );
    }
}
