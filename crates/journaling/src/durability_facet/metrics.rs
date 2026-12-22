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

//! Pre-resolved metric handles for the durability facet.
//!
//! Journaling happens on every actor message, so the facet resolves its handles once in
//! `on_attach` instead of looking them up (and allocating label strings) per call. Every
//! series carries only the bounded `tenant_id` and `namespace` labels plus a closed-enum
//! label (`phase`, `outcome`, `trigger`); actor ids are never used as labels.

use crate::tenant_scope::TenantScope;
use metrics::{Counter, Histogram};
use plexspaces_common::RequestContextExt;

/// What caused a checkpoint to be written; the closed set of values for the `trigger` label.
#[derive(Clone, Copy)]
pub(super) enum CheckpointTrigger {
    /// Periodic checkpoint after `after_method` reached the configured interval.
    Interval,
    /// Checkpoint written during graceful actor stop.
    Stop,
    /// Checkpoint attempted when an EXIT signal was received.
    Exit,
}

impl CheckpointTrigger {
    fn label(self) -> &'static str {
        match self {
            Self::Interval => "interval",
            Self::Stop => "stop",
            Self::Exit => "exit",
        }
    }
}

/// Counters and duration histogram for one checkpoint trigger.
#[derive(Clone)]
pub(super) struct CheckpointMetrics {
    /// `plexspaces_journaling_checkpoints_created_total`
    pub created: Counter,
    /// `plexspaces_journaling_checkpoint_errors_total`
    pub errors: Counter,
    /// `plexspaces_journaling_checkpoint_duration_seconds`
    pub duration: Histogram,
}

impl CheckpointMetrics {
    fn new(tenant_id: &str, namespace: &str, trigger: CheckpointTrigger) -> Self {
        let tenant_id = tenant_id.to_string();
        let namespace = namespace.to_string();
        let trigger = trigger.label();
        Self {
            created: metrics::counter!(
                "plexspaces_journaling_checkpoints_created_total",
                "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone(), "trigger" => trigger
            ),
            errors: metrics::counter!(
                "plexspaces_journaling_checkpoint_errors_total",
                "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone(), "trigger" => trigger
            ),
            duration: metrics::histogram!(
                "plexspaces_journaling_checkpoint_duration_seconds",
                "tenant_id" => tenant_id, "namespace" => namespace, "trigger" => trigger
            ),
        }
    }
}

/// All metric handles used by an attached [`super::DurabilityFacet`].
#[derive(Clone)]
pub(super) struct DurabilityMetrics {
    /// `plexspaces_journaling_entries_appended_total`
    pub entries_appended: Counter,
    /// `plexspaces_journaling_append_duration_seconds{phase="message_received"}`
    pub append_received: Histogram,
    /// `plexspaces_journaling_append_duration_seconds{phase="message_processed"}`
    pub append_processed: Histogram,
    /// `plexspaces_journaling_replays_total{outcome="success"}`
    pub replays_succeeded: Counter,
    /// `plexspaces_journaling_replays_total{outcome="error"}`
    pub replays_failed: Counter,
    /// `plexspaces_journaling_replay_duration_seconds`
    pub replay_duration: Histogram,
    /// Periodic checkpoints.
    pub checkpoint_interval: CheckpointMetrics,
    /// Graceful-stop checkpoints.
    pub checkpoint_stop: CheckpointMetrics,
    /// EXIT-signal checkpoints.
    pub checkpoint_exit: CheckpointMetrics,
}

impl DurabilityMetrics {
    /// Resolves every handle for the tenant and namespace the facet is attached in.
    pub(super) fn new(scope: &TenantScope) -> Self {
        let ctx = scope.request_context();
        let (tenant_id, namespace) = (ctx.tenant_id().to_string(), ctx.namespace().to_string());
        let append = |phase: &'static str| {
            metrics::histogram!(
                "plexspaces_journaling_append_duration_seconds",
                "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone(), "phase" => phase
            )
        };
        let replays = |outcome: &'static str| {
            metrics::counter!(
                "plexspaces_journaling_replays_total",
                "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone(), "outcome" => outcome
            )
        };
        Self {
            entries_appended: scope.counter("plexspaces_journaling_entries_appended_total"),
            append_received: append("message_received"),
            append_processed: append("message_processed"),
            replays_succeeded: replays("success"),
            replays_failed: replays("error"),
            replay_duration: metrics::histogram!(
                "plexspaces_journaling_replay_duration_seconds",
                "tenant_id" => tenant_id.clone(), "namespace" => namespace.clone()
            ),
            checkpoint_interval: CheckpointMetrics::new(
                &tenant_id,
                &namespace,
                CheckpointTrigger::Interval,
            ),
            checkpoint_stop: CheckpointMetrics::new(
                &tenant_id,
                &namespace,
                CheckpointTrigger::Stop,
            ),
            checkpoint_exit: CheckpointMetrics::new(
                &tenant_id,
                &namespace,
                CheckpointTrigger::Exit,
            ),
        }
    }
}
