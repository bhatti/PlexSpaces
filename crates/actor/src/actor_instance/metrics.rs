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

//! Metric helpers for the actor runtime: the shared label set, the per-message handle cache of
//! the message loop, and the bounded error labels.
//!
//! Every series carries `tenant_id` and `namespace` plus closed-enum labels (`outcome`,
//! `reason`, `operation`) and the bounded `message_type`. The actor type and actor id are
//! caller-chosen, so they are never labels (they appear in span and log fields).
//!
//! Lifecycle metrics (a handful per actor) go through [`ActorLabels`]; per-message metrics go
//! through [`ActorHotMetrics`], which resolves every counter and histogram handle once per
//! message type so the loop never builds a metric key per message.

use std::collections::HashMap;
use std::sync::Arc;

use metrics::{Counter, Histogram, SharedString};
use plexspaces_facet::FacetError;

use crate::actor_registry::{MessageTypeLabels, OTHER_MESSAGE_TYPE_LABEL};
use crate::{ActorContext, ActorId};

/// Variant name of an error for use as a bounded metric label.
///
/// Takes the leading identifier of the `Debug` form, which for an enum is the variant name; the
/// payload (message text, ids) is never part of the label. A value without a leading identifier
/// (a string, a number) maps to `unknown` so the label is never empty.
pub(super) fn error_kind(error: &impl std::fmt::Debug) -> String {
    let kind: String = format!("{error:?}")
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if kind.is_empty() {
        "unknown".to_string()
    } else {
        kind
    }
}

/// Bounded label for a facet interception failure (never the free-form error text).
pub(super) fn facet_error_kind(error: &FacetError) -> &'static str {
    match error {
        FacetError::NotFound(_) => "not_found",
        FacetError::ConfigurationError(_) => "configuration_error",
        FacetError::AlreadyAttached(_) => "already_attached",
        FacetError::InvalidConfig(_) => "invalid_config",
        FacetError::AttachmentFailed(_) => "attachment_failed",
        FacetError::DetachmentFailed(_) => "detachment_failed",
        FacetError::InterceptionFailed(_) => "interception_failed",
        FacetError::NotImplemented(_) => "not_implemented",
    }
}

/// Counts and logs errors returned by a facet lifecycle hook that must not fail the actor.
///
/// `operation` names the hook (`on_init_complete`, `on_terminate_start`, `on_detach`); it is a
/// closed set, so it is safe as a label.
pub(super) fn report_facet_errors(
    labels: &ActorLabels,
    actor_id: &ActorId,
    operation: &'static str,
    errors: &[FacetError],
) {
    for error in errors {
        labels
            .counter_with2(
                "plexspaces_actor_facet_hook_errors_total",
                ("operation", operation),
                ("reason", facet_error_kind(error)),
            )
            .increment(1);
        tracing::warn!(
            actor_id = %actor_id,
            operation,
            error = %error,
            "Facet lifecycle hook returned error (non-fatal)"
        );
    }
}

/// Label set shared by every per-actor metric: tenant and namespace.
///
/// Built once per lifecycle phase (start, shutdown) or once per message loop, so a phase that
/// emits several metrics clones the two strings once instead of once per metric.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ActorLabels {
    tenant_id: String,
    namespace: String,
}

impl ActorLabels {
    /// Labels for an actor running with `context`.
    pub(super) fn new(context: &ActorContext) -> Self {
        Self {
            tenant_id: context.tenant_id.clone(),
            namespace: context.namespace.clone(),
        }
    }

    /// Counter named `name` carrying only the shared labels.
    pub(super) fn counter(&self, name: &'static str) -> Counter {
        metrics::counter!(name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone()
        )
    }

    /// Counter named `name` with one extra label.
    pub(super) fn counter_with(
        &self,
        name: &'static str,
        key: &'static str,
        value: impl Into<SharedString>,
    ) -> Counter {
        metrics::counter!(name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
            key => value
        )
    }

    /// Counter named `name` with two extra labels.
    pub(super) fn counter_with2(
        &self,
        name: &'static str,
        first: (&'static str, impl Into<SharedString>),
        second: (&'static str, impl Into<SharedString>),
    ) -> Counter {
        metrics::counter!(name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
            first.0 => first.1,
            second.0 => second.1
        )
    }

    /// Histogram named `name` carrying only the shared labels.
    pub(super) fn histogram(&self, name: &'static str) -> Histogram {
        metrics::histogram!(name,
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone()
        )
    }

    /// Counts one lifecycle state transition (`from` and `to` are closed sets of state names).
    pub(super) fn record_transition(&self, from: &'static str, to: &'static str) {
        metrics::counter!("plexspaces_actor_state_transitions_total",
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
            "from" => from,
            "to" => to
        )
        .increment(1);
    }

    /// Per-message-type counter: shared labels plus `message_type` and, for the processed
    /// counter, `outcome`.
    fn message_counter(
        &self,
        name: &'static str,
        message_type: &str,
        outcome: Option<&'static str>,
    ) -> Counter {
        match outcome {
            Some(outcome) => metrics::counter!(name,
                "tenant_id" => self.tenant_id.clone(),
                "namespace" => self.namespace.clone(),
                "message_type" => message_type.to_string(),
                "outcome" => outcome
            ),
            None => metrics::counter!(name,
                "tenant_id" => self.tenant_id.clone(),
                "namespace" => self.namespace.clone(),
                "message_type" => message_type.to_string()
            ),
        }
    }
}

/// Index of a message type in [`ActorHotMetrics`], resolved once per message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MessageSlot(usize);

/// Metric handles of one (bounded) message type label.
///
/// `received` is registered when the type is first seen; the outcome series are registered on
/// first use so a type that never fails never exposes an error series.
struct MessageTypeMetrics {
    label: String,
    received: Counter,
    processed_ok: Option<Counter>,
    processed_err: Option<Counter>,
    short_circuited: Option<Counter>,
    processed_rejected: Option<Counter>,
}

impl MessageTypeMetrics {
    fn new(labels: &ActorLabels, label: &str) -> Self {
        Self {
            label: label.to_string(),
            received: labels.message_counter(
                "plexspaces_actor_messages_received_total",
                label,
                None,
            ),
            processed_ok: None,
            processed_err: None,
            short_circuited: None,
            processed_rejected: None,
        }
    }
}

/// Metric handle cache for the actor message loop.
///
/// The `metrics` registry resolves a key through a concurrent map on every
/// `metrics::counter!()`, even when the series exists. This cache resolves each message type to a
/// [`MessageSlot`] with one local hash lookup (no allocation) and then reaches the handles by
/// index. Which message types may become labels is decided per metric scope, shared by every
/// actor of the tenant and namespace ([`MessageTypeLabels`]); other types share the
/// [`OTHER_MESSAGE_TYPE_LABEL`] slot, so a sender cannot mint unlimited series or handles.
///
/// Owned by the message loop task, so no synchronization is needed.
pub(super) struct ActorHotMetrics {
    labels: ActorLabels,
    admission: Arc<MessageTypeLabels>,
    slots: HashMap<String, usize>,
    types: Vec<MessageTypeMetrics>,
    other: Option<usize>,
    ping: Counter,
    /// Handler latency across message types: one histogram per actor scope keeps the quantile
    /// series count independent of the message-type cardinality.
    processing: Histogram,
    /// Messages seen, to sample the latency clock: see [`Self::start_clock`].
    seen: u32,
}

/// One message in this many has its handler latency measured. Counters stay exact; the clock
/// reads and the histogram write of every message cost more than a trivial handler itself, and a
/// 1-in-64 sample keeps the quantiles faithful for any steady load.
const LATENCY_SAMPLE_EVERY: u32 = 64;

impl ActorHotMetrics {
    /// Cache for the actor described by `labels`, whose scope admits message types through
    /// `admission`; the fixed-label ping counter is registered now.
    pub(super) fn new(labels: ActorLabels, admission: Arc<MessageTypeLabels>) -> Self {
        let ping = labels.counter("plexspaces_actor_ping_total");
        let processing = labels.histogram("plexspaces_actor_message_processing_duration_seconds");
        Self {
            labels,
            admission,
            slots: HashMap::new(),
            types: Vec::new(),
            other: None,
            ping,
            processing,
            seen: 0,
        }
    }

    /// Starts the latency clock for the message about to be processed: the first message and
    /// then one in [`LATENCY_SAMPLE_EVERY`]; `None` for the rest.
    pub(super) fn start_clock(&mut self) -> Option<std::time::Instant> {
        let sampled = self.seen % LATENCY_SAMPLE_EVERY == 0;
        self.seen = self.seen.wrapping_add(1);
        sampled.then(std::time::Instant::now)
    }

    /// Resolves `message_type` to its slot, registering the received series on first sight.
    pub(super) fn slot(&mut self, message_type: &str) -> MessageSlot {
        if let Some(&index) = self.slots.get(message_type) {
            return MessageSlot(index);
        }
        if self.admission.admit(message_type) {
            let index = self.types.len();
            self.types
                .push(MessageTypeMetrics::new(&self.labels, message_type));
            self.slots.insert(message_type.to_string(), index);
            return MessageSlot(index);
        }
        let labels = &self.labels;
        let types = &mut self.types;
        let index = *self.other.get_or_insert_with(|| {
            types.push(MessageTypeMetrics::new(labels, OTHER_MESSAGE_TYPE_LABEL));
            types.len() - 1
        });
        MessageSlot(index)
    }

    /// The shared labels of this actor.
    pub(super) fn labels(&self) -> &ActorLabels {
        &self.labels
    }

    /// Bounded label of the slot's message type.
    pub(super) fn label(&self, slot: MessageSlot) -> &str {
        &self.types[slot.0].label
    }

    /// Counts a message of the slot's type as received.
    pub(super) fn count_received(&self, slot: MessageSlot) {
        self.types[slot.0].received.increment(1);
    }

    /// Counts an answered `__PING__` control message.
    pub(super) fn count_ping(&self) {
        self.ping.increment(1);
    }

    /// Counts a message as processed successfully and records its latency.
    pub(super) fn record_ok(&mut self, slot: MessageSlot, started: Option<std::time::Instant>) {
        let labels = &self.labels;
        let entry = &mut self.types[slot.0];
        let label = entry.label.as_str();
        entry
            .processed_ok
            .get_or_insert_with(|| {
                labels.message_counter(
                    "plexspaces_actor_messages_processed_total",
                    label,
                    Some("success"),
                )
            })
            .increment(1);
        if let Some(started) = started {
            self.processing.record(started.elapsed().as_secs_f64());
        }
    }

    /// Counts a message whose processing failed.
    pub(super) fn record_err(&mut self, slot: MessageSlot) {
        let labels = &self.labels;
        let entry = &mut self.types[slot.0];
        let label = entry.label.as_str();
        entry
            .processed_err
            .get_or_insert_with(|| {
                labels.message_counter(
                    "plexspaces_actor_messages_processed_total",
                    label,
                    Some("error"),
                )
            })
            .increment(1);
    }

    /// Counts a message a facet answered instead of the handler. These also count as processed
    /// successfully; this series says how many of those the handler never saw.
    pub(super) fn record_short_circuit(&mut self, slot: MessageSlot) {
        let labels = &self.labels;
        let entry = &mut self.types[slot.0];
        let label = entry.label.as_str();
        entry
            .short_circuited
            .get_or_insert_with(|| {
                labels.message_counter(
                    "plexspaces_actor_messages_short_circuited_total",
                    label,
                    None,
                )
            })
            .increment(1);
    }

    /// Counts a message a facet refused: processed with outcome `rejected` (so received equals the
    /// outcome sum) and, by rejecting facet and code, in the rejection counter. Neither is an
    /// ok or an error outcome: the handler never ran and the actor did not fail.
    pub(super) fn record_rejected(&mut self, slot: MessageSlot, facet: &str, code: &'static str) {
        let labels = &self.labels;
        let entry = &mut self.types[slot.0];
        let label = entry.label.as_str();
        entry
            .processed_rejected
            .get_or_insert_with(|| {
                labels.message_counter(
                    "plexspaces_actor_messages_processed_total",
                    label,
                    Some("rejected"),
                )
            })
            .increment(1);
        labels
            .counter_with2(
                "plexspaces_actor_messages_rejected_total",
                ("facet", facet.to_string()),
                ("code", code),
            )
            .increment(1);
    }

    /// Counts a handler failure by error variant (error path only, so the key is built per call).
    pub(super) fn record_processing_error(&self, slot: MessageSlot, reason: String) {
        metrics::counter!("plexspaces_actor_message_processing_errors_total",
            "tenant_id" => self.labels.tenant_id.clone(),
            "namespace" => self.labels.namespace.clone(),
            "message_type" => self.label(slot).to_string(),
            "reason" => reason
        )
        .increment(1);
    }

    /// Counts a facet failure raised before the handler ran.
    pub(super) fn record_intercept_error(&self, error: &FacetError) {
        self.labels
            .counter_with(
                "plexspaces_actor_facet_intercept_errors_total",
                "reason",
                facet_error_kind(error),
            )
            .increment(1);
    }

    /// The `message_type` labels currently tracked, in registration order, including the
    /// overflow label once it exists.
    #[cfg(test)]
    pub(super) fn tracked_labels(&self) -> Vec<&str> {
        self.types.iter().map(|t| t.label.as_str()).collect()
    }

    /// Whether the outcome series of `slot` have been registered: (ok, err, short-circuit).
    #[cfg(test)]
    pub(super) fn registered_outcomes(&self, slot: MessageSlot) -> (bool, bool, bool) {
        let entry = &self.types[slot.0];
        (
            entry.processed_ok.is_some(),
            entry.processed_err.is_some(),
            entry.short_circuited.is_some(),
        )
    }
}
