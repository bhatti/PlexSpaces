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

//! Conversions between the three views of a node (registry object, node registration, SWIM
//! member) and the small predicates about addresses, ids and heartbeat age that go with them.

use std::time::Duration;

use prost_types::Timestamp;

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::Clock;
use plexspaces_proto::common::v1::Metadata as CommonMetadata;
use plexspaces_proto::node::v1::NodeRegistration;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

use super::config::UNKNOWN_NODE_ID_PREFIX;
use super::registry::NodeRegistry;
use super::swim::{NodeState, SwimMember};
use crate::node_address::canonical_node_address_key;

impl NodeRegistry {
    /// Convert ObjectRegistration to NodeRegistration
    pub(super) fn to_node_registration(obj_reg: &ObjectRegistration) -> NodeRegistration {
        // Node placement depends on the original label values (for example cluster=heat),
        // so reconstruct capabilities from metadata labels first and only use the bare
        // capability list as a fallback for presence-only flags.
        let mut capabilities = obj_reg
            .metadata
            .as_ref()
            .map(|metadata| metadata.labels.clone())
            .unwrap_or_default();
        for capability in &obj_reg.capabilities {
            capabilities
                .entry(capability.clone())
                .or_insert_with(|| "true".to_string());
        }

        NodeRegistration {
            node_role: Self::node_role_of(&obj_reg.object_id),
            node_id: obj_reg.object_id.clone(),
            node_address: obj_reg.grpc_address.clone(),
            capabilities,
            status: plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
            last_heartbeat: obj_reg.last_heartbeat,
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: obj_reg.created_at,
            resource_hints: None,
        }
    }

    /// The role a node id implies: the id prefix is the one source of truth for a thin node, so a
    /// row read back from the database keeps its role.
    fn node_role_of(node_id: &str) -> i32 {
        use plexspaces_proto::node::v1::NodeRole;
        if plexspaces_common::is_thin_node_id(node_id) {
            NodeRole::NodeRoleThin as i32
        } else {
            NodeRole::NodeRoleFull as i32
        }
    }

    /// Whether a system row names an id of the thin namespace without the owning full node a
    /// thin row always carries: a full node wrote it, so it is never adopted into the cache or
    /// SWIM (the registration path refuses the same pair, `require_may_register`).
    pub(super) fn is_full_row_with_thin_id(obj_reg: &ObjectRegistration) -> bool {
        plexspaces_common::is_thin_node_id(&obj_reg.object_id) && obj_reg.owner_node_id.is_empty()
    }

    /// Convert NodeRegistration to ObjectRegistration.
    /// Capabilities (e.g. "cluster") are mirrored into metadata.labels so resource-based
    /// routing (NodeSelector, CapacityTracker) and list_nodes cluster filter stay aligned.
    /// `owner_node_id` is the full node that holds a thin node's socket ("" for a full node).
    pub(super) fn to_object_registration(
        clock: &dyn Clock,
        node_reg: &NodeRegistration,
        ctx: &RequestContext,
        owner_node_id: &str,
    ) -> ObjectRegistration {
        let timestamp = Self::now_timestamp(clock);

        let metadata = if node_reg.capabilities.is_empty() {
            None
        } else {
            Some(CommonMetadata {
                labels: node_reg.capabilities.clone(),
                ..Default::default()
            })
        };

        ObjectRegistration {
            object_type: ObjectType::ObjectTypeNode as i32,
            object_id: node_reg.node_id.clone(),
            object_name: format!("Node {}", node_reg.node_id),
            node_id: node_reg.node_id.clone(),
            grpc_address: node_reg.node_address.clone(),
            object_category: "Node".to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            health_status: HealthStatus::HealthStatusHealthy as i32,
            capabilities: node_reg.capabilities.keys().cloned().collect(),
            metadata,
            created_at: node_reg.registered_at.or(Some(timestamp)),
            updated_at: Some(timestamp),
            last_heartbeat: node_reg.last_heartbeat.or(Some(timestamp)),
            owner_node_id: owner_node_id.to_string(),
            ..Default::default()
        }
    }

    /// Convert SwimMember to NodeRegistration
    pub(super) fn swim_member_to_node_registration(&self, member: &SwimMember) -> NodeRegistration {
        let status = match member.state {
            NodeState::Alive => plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
            NodeState::Suspect => plexspaces_proto::node::v1::NodeStatus::NodeStatusBusy as i32,
            NodeState::Dead | NodeState::Left => {
                plexspaces_proto::node::v1::NodeStatus::NodeStatusStopped as i32
            }
        };

        NodeRegistration {
            node_role: Self::node_role_of(&member.node_id),
            node_id: member.node_id.clone(),
            node_address: member.address.clone(),
            capabilities: member.metadata.clone(),
            status,
            // SWIM times probes on the monotonic clock; its age is subtracted from the injected
            // wall clock to get the heartbeat time.
            last_heartbeat: member.last_probe_success.map(|t| {
                let age_ms = i64::try_from(t.elapsed().as_millis()).unwrap_or(i64::MAX);
                timestamp_from_ms(self.clock.now_ms().saturating_sub(age_ms))
            }),
            actor_count: 0,
            message_count: 0,
            error_count: member.failed_probes as u64,
            registered_at: None,
            resource_hints: None,
        }
    }

    /// Whether `node_id` is a placeholder id (`_unknown_...`) given to a seed node before its
    /// real id is known.
    pub fn is_unknown_node_id(node_id: &str) -> bool {
        node_id.starts_with(UNKNOWN_NODE_ID_PREFIX)
    }

    pub(super) fn addresses_match(left: &str, right: &str) -> bool {
        canonical_node_address_key(left) == canonical_node_address_key(right)
    }

    /// The injected clock's current time. Decision: every heartbeat this registry stamps or
    /// judges reads the injected `Clock`, so a test shares one `ManualClock` with the object
    /// registry; the rejected alternative is reading the system clock here.
    pub(super) fn now_timestamp(clock: &dyn Clock) -> Timestamp {
        timestamp_from_ms(clock.now_ms())
    }

    /// Whether `timestamp` is at most `max_age` older than the injected clock's now; a
    /// timestamp ahead of the clock (skew) counts as age zero.
    pub(super) fn timestamp_within_age(
        &self,
        timestamp: Option<&Timestamp>,
        max_age: Duration,
    ) -> bool {
        let Some(timestamp) = timestamp else {
            return false;
        };
        let timestamp_ms = timestamp
            .seconds
            .saturating_mul(1000)
            .saturating_add(i64::from(timestamp.nanos.max(0)) / 1_000_000);
        let age_ms = self.clock.now_ms().saturating_sub(timestamp_ms).max(0);
        u128::try_from(age_ms).unwrap_or_default() <= max_age.as_millis()
    }

    pub(super) fn object_registration_is_recent(
        &self,
        registration: &ObjectRegistration,
        active_node_window: Duration,
    ) -> bool {
        // Only use last_heartbeat for liveness. updated_at reflects when the registration record
        // was last written (ObjectRegistryImpl::register() always stamps it with now), so it
        // cannot distinguish a freshly-written stale node from an active one.
        self.timestamp_within_age(registration.last_heartbeat.as_ref(), active_node_window)
    }
}

/// `Timestamp` of `ms` epoch milliseconds.
fn timestamp_from_ms(ms: i64) -> Timestamp {
    Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    }
}
