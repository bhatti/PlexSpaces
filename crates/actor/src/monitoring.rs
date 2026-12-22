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

//! Shard-group operation metrics.
//!
//! The shard-group service (`plexspaces-services`) records its per-node operation counters
//! through these helpers so the series names and labels live in one place next to the
//! readers in [`crate::prometheus_text`].
//!
//! Every series carries `node_id` (bounded by the cluster size) plus the `tenant_id` and
//! `namespace` of the request; group and shard ids are never labels.

use crate::{RequestContext, RequestContextExt};

/// Counts one increment of the shard counter `name` for the request scope on `node_id`.
#[inline]
fn count(name: &'static str, ctx: &RequestContext, node_id: &str) {
    metrics::counter!(
        name,
        "node_id" => node_id.to_string(),
        "tenant_id" => ctx.tenant_id().to_string(),
        "namespace" => ctx.namespace().to_string()
    )
    .increment(1);
}

/// Shard group created on this node.
#[inline]
pub fn record_node_shard_groups_created(ctx: &RequestContext, node_id: &str) {
    count("plexspaces_actor_shard_groups_created_total", ctx, node_id);
}

/// Message sent to a shard actor from this node.
#[inline]
pub fn record_node_shard_messages_sent(ctx: &RequestContext, node_id: &str) {
    count("plexspaces_actor_shard_messages_sent_total", ctx, node_id);
}

/// Message received from shard processing on this node.
#[inline]
pub fn record_node_shard_messages_received(ctx: &RequestContext, node_id: &str) {
    count(
        "plexspaces_actor_shard_messages_received_total",
        ctx,
        node_id,
    );
}

/// Shard collective operation on this node.
#[inline]
pub fn record_node_shard_operation(ctx: &RequestContext, node_id: &str) {
    count("plexspaces_actor_shard_operations_total", ctx, node_id);
}

/// Failed shard collective operation on this node.
#[inline]
pub fn record_node_shard_operation_failed(ctx: &RequestContext, node_id: &str) {
    count(
        "plexspaces_actor_shard_operations_failed_total",
        ctx,
        node_id,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_metrics::{keys, series_label_keys};

    #[test]
    fn shard_counters_carry_node_tenant_and_namespace_only() {
        let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
        let series = series_label_keys(|| {
            record_node_shard_groups_created(&ctx, "n1");
            record_node_shard_messages_sent(&ctx, "n1");
            record_node_shard_messages_received(&ctx, "n1");
            record_node_shard_operation(&ctx, "n1");
            record_node_shard_operation_failed(&ctx, "n1");
        });

        assert_eq!(series.len(), 5);
        for (name, label_keys) in series {
            assert_eq!(
                label_keys,
                [keys(&["namespace", "node_id", "tenant_id"])],
                "{name}"
            );
        }
    }
}
