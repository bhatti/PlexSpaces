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
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! R.E.D. recorders behind the typed `Record*` RPCs.
//!
//! Every caller-supplied string (error type, activation type, channel operation and backend) is
//! folded into a closed set before it becomes a label, so a caller cannot mint unbounded series.

use plexspaces_actor::ScopeLabels;

pub(super) fn prost_duration_secs(d: &Option<prost_types::Duration>) -> f64 {
    d.as_ref()
        .map(|x| x.seconds as f64 + f64::from(x.nanos) / 1_000_000_000.0)
        .unwrap_or(0.0)
}

/// Record message routing R.E.D. metrics.
///
/// Emits the same series as the actor runtime, labelled with the bounded `scope`. `error_type`
/// comes from the caller, so it is folded into the closed
/// [`plexspaces_actor::ROUTING_FAILURE_REASONS`] set (`unknown` when empty, `other` when
/// unrecognized) before it becomes the `reason` label.
pub(super) fn record_message_routing_red(
    scope: &ScopeLabels,
    success: bool,
    duration_secs: f64,
    error_type: &str,
) {
    metrics::counter!(
        "plexspaces_actor_messages_routed_total",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
    )
    .increment(1);
    if !success {
        let reason = if error_type.is_empty() {
            "unknown"
        } else {
            plexspaces_actor::ROUTING_FAILURE_REASONS
                .iter()
                .copied()
                .find(|known| *known == error_type)
                .unwrap_or("other")
        };
        metrics::counter!(
            "plexspaces_actor_messages_failed_total",
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
            "reason" => reason,
        )
        .increment(1);
    }
    metrics::histogram!(
        "plexspaces_actor_message_routing_duration_seconds",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
    )
    .record(duration_secs);
}

/// Activation types that may be `activation_type` label values; the type comes from the
/// caller, so anything else is folded into `other` (and an empty one into `unknown`).
pub const ACTIVATION_TYPES: [&str; 4] = ["lazy", "eager", "prewarm", "virtual"];

/// The bounded `activation_type` label for a caller-supplied type.
pub(super) fn activation_type_label(activation_type: &str) -> &'static str {
    if activation_type.is_empty() {
        return "unknown";
    }
    ACTIVATION_TYPES
        .iter()
        .copied()
        .find(|known| *known == activation_type)
        .unwrap_or("other")
}

/// Record actor activation R.E.D. metrics. `activation_type` is folded into the closed set
/// [`ACTIVATION_TYPES`] (plus `unknown` and `other`) before it becomes a label.
pub(super) fn record_actor_activation_red(
    scope: &ScopeLabels,
    activation_type: &str,
    success: bool,
    duration_secs: f64,
) {
    let at = activation_type_label(activation_type);
    metrics::counter!(
        "plexspaces_actor_activations_total",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
        "activation_type" => at,
    )
    .increment(1);
    if !success {
        metrics::counter!(
            "plexspaces_actor_activation_errors_total",
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
        )
        .increment(1);
    }
    metrics::histogram!(
        "plexspaces_actor_activation_duration_seconds",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
        "activation_type" => at,
    )
    .record(duration_secs);
}

/// Label for an operation/backend the caller reported that is not in the closed set.
const UNKNOWN_CHANNEL_LABEL: &str = "other";

/// Record channel operation R.E.D. metrics. `operation` and `backend` come from the caller and
/// are folded into the closed channel sets (`other` when unrecognized) before they become labels.
pub(super) fn record_channel_metrics_red(
    scope: &ScopeLabels,
    operation: &str,
    backend: &str,
    success: bool,
    duration_secs: f64,
) {
    let op = plexspaces_channel::ChannelOperation::from_label(operation).map_or(
        UNKNOWN_CHANNEL_LABEL,
        plexspaces_channel::ChannelOperation::as_str,
    );
    let be = plexspaces_channel::known_backend_label(backend).unwrap_or(UNKNOWN_CHANNEL_LABEL);
    metrics::counter!(
        "plexspaces_channel_operations_total",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
        "operation" => op,
        "backend" => be,
    )
    .increment(1);
    if !success {
        metrics::counter!(
            "plexspaces_channel_errors_total",
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone(),
            "operation" => op,
            "backend" => be,
        )
        .increment(1);
    }
    metrics::histogram!(
        "plexspaces_channel_operation_duration_seconds",
        "tenant_id" => scope.tenant_id.clone(),
        "namespace" => scope.namespace.clone(),
        "operation" => op,
        "backend" => be,
    )
    .record(duration_secs);
}
