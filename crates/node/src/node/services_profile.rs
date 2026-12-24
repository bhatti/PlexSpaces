// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which services a node starts: `runtime.services` resolved into plain flags.
//!
//! # Purpose
//! A full node serves inbound callers (gRPC, HTTP, WebSocket) and probes its peers; a thin worker
//! (`docs/websocket.md`, "A node behind a firewall") only dials out. The profile names the usual
//! sets and each flag overrides it, so a worker can keep one service a profile drops (the object
//! store, say) without a new profile. `Node::start` reads these flags and nothing else about the
//! profile.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_proto::node::v1::{ServiceProfile, ServicesConfig};

/// The services a node starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResolvedServices {
    /// The single listening port (gRPC, HTTP/WebSocket routes, blob REST, dashboard).
    pub(super) listener: bool,
    /// Cluster membership probing and the connections to seed nodes.
    pub(super) swim: bool,
    /// The object store service.
    pub(super) blob: bool,
}

impl ResolvedServices {
    /// The profile's choices with the explicit flags laid over them; unset is the FULL profile.
    pub(super) fn of(config: Option<&ServicesConfig>) -> Self {
        let Some(config) = config else {
            return Self::FULL;
        };
        let base = match ServiceProfile::try_from(config.profile) {
            Ok(ServiceProfile::ServiceProfileThinWorker) => Self::THIN_WORKER,
            _ => Self::FULL,
        };
        Self {
            listener: config.listener.unwrap_or(base.listener),
            swim: config.swim.unwrap_or(base.swim),
            blob: config.blob.unwrap_or(base.blob),
        }
    }

    const FULL: Self = Self {
        listener: true,
        swim: true,
        blob: true,
    };

    /// Dials out and listens on nothing; the object store stays for fetching configuration.
    const THIN_WORKER: Self = Self {
        listener: false,
        swim: false,
        blob: true,
    };

    /// A node with no listener is reached only through the session it opens, so it needs one.
    pub(super) fn check(self, has_gateway: bool) -> Result<Self, NodeError> {
        if !self.listener && !has_gateway {
            return Err(NodeError::ConfigError(
                "runtime.services turns the listener off, so the node listens on no port: it needs runtime.gateway to be reachable"
                    .to_string(),
            ));
        }
        Ok(self)
    }
}

impl Node {
    /// The services this node starts, from its release spec.
    pub(super) async fn resolved_services(&self) -> Result<ResolvedServices, NodeError> {
        let release_spec = self.release_spec.read().await;
        let runtime = release_spec.as_ref().and_then(|spec| spec.runtime.as_ref());
        ResolvedServices::of(runtime.and_then(|r| r.services.as_ref()))
            .check(runtime.is_some_and(|r| r.gateway.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(profile: ServiceProfile) -> ServicesConfig {
        ServicesConfig {
            profile: profile as i32,
            ..Default::default()
        }
    }

    #[test]
    fn no_services_config_is_the_full_profile() {
        assert_eq!(ResolvedServices::of(None), ResolvedServices::FULL);
        assert_eq!(
            ResolvedServices::of(Some(&ServicesConfig::default())),
            ResolvedServices::FULL
        );
    }

    #[test]
    fn the_thin_worker_profile_listens_on_nothing_and_keeps_the_object_store() {
        let resolved = ResolvedServices::of(Some(&config(ServiceProfile::ServiceProfileThinWorker)));
        assert_eq!(
            resolved,
            ResolvedServices {
                listener: false,
                swim: false,
                blob: true
            }
        );
    }

    #[test]
    fn an_explicit_flag_overrides_the_profile_either_way() {
        let worker_with_swim = ServicesConfig {
            swim: Some(true),
            blob: Some(false),
            ..config(ServiceProfile::ServiceProfileThinWorker)
        };
        let resolved = ResolvedServices::of(Some(&worker_with_swim));
        assert_eq!((resolved.listener, resolved.swim, resolved.blob), (false, true, false));
        let full_without_blob = ServicesConfig {
            blob: Some(false),
            ..config(ServiceProfile::ServiceProfileFull)
        };
        assert!(!ResolvedServices::of(Some(&full_without_blob)).blob);
    }

    #[test]
    fn a_node_with_no_listener_needs_a_gateway() {
        let worker = ResolvedServices::of(Some(&config(ServiceProfile::ServiceProfileThinWorker)));
        assert!(worker.check(false).is_err());
        assert!(worker.check(true).is_ok());
        assert!(ResolvedServices::FULL.check(false).is_ok());
    }
}
