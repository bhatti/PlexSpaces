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

//! Per-scope metric handles of the message routing path.
//!
//! Every routed message increments a counter and records a latency, so the handles are
//! resolved once per `(tenant, namespace)` scope and then shared: the hot path pays one
//! read-locked lookup and no allocation.
//!
//! The namespace label is the namespace of the *target actor*, and only scopes that have an
//! actor registered in this registry are admitted ([`ScopedMetrics::admit`]), at most
//! [`MAX_METRIC_SCOPES`] of them. Traffic for any other scope (a tell to an actor that does not
//! exist, a made-up namespace in a request header) is counted under the fixed `other` scope, so
//! a caller cannot mint series or handles by choosing names.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use metrics::{Counter, Histogram};

use crate::metric_scopes::BoundedScopes;

/// Distinct `message_type` label values per scope before further types are folded into
/// [`OTHER_MESSAGE_TYPE_LABEL`].
pub(crate) const MAX_MESSAGE_TYPE_LABELS: usize = 64;

/// Label used for message types beyond [`MAX_MESSAGE_TYPE_LABELS`].
pub(crate) const OTHER_MESSAGE_TYPE_LABEL: &str = "other";

/// The `message_type` label values admitted in one metric scope, shared by all its actors.
///
/// Message types are chosen by senders, so the set that may become label values is bounded per
/// scope (not per actor): the union over the scope's actors cannot exceed
/// [`MAX_MESSAGE_TYPE_LABELS`].
#[derive(Default)]
pub(crate) struct MessageTypeLabels {
    admitted: Mutex<HashSet<String>>,
}

impl MessageTypeLabels {
    /// Whether `message_type` may be used as a label value; admits it if the scope has room.
    pub(crate) fn admit(&self, message_type: &str) -> bool {
        let mut admitted = self
            .admitted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if admitted.contains(message_type) {
            return true;
        }
        if admitted.len() < MAX_MESSAGE_TYPE_LABELS {
            admitted.insert(message_type.to_string());
            return true;
        }
        false
    }
}

/// Outcome of a `tell_reliable` call.
#[derive(Clone, Copy)]
pub(crate) enum TellReliableOutcome {
    /// Delivered straight to the actor.
    Direct,
    /// Stored in the outbox for retry.
    Outbox,
    /// Neither path worked.
    Failed,
    /// A local mailbox was full; the caller got the error and nothing was stored.
    RejectedLocalFull,
}

/// Why a registry-level ask failed.
#[derive(Clone, Copy)]
pub(crate) enum AskFailure {
    /// The request could not be dispatched.
    Dispatch,
    /// The reply channel closed before a reply arrived.
    ChannelClosed,
    /// No reply within the timeout.
    Timeout,
}

/// One delivery in this many has its routing latency measured.
const ROUTING_SAMPLE_EVERY: u32 = 64;

/// Handles of the routing series of one tenant and namespace.
pub(crate) struct ScopeMetrics {
    tenant_id: String,
    namespace: String,
    routed: Counter,
    routing_duration: Histogram,
    /// Deliveries seen, to sample the routing clock: see [`Self::start_routing_clock`].
    routing_seen: std::sync::atomic::AtomicU32,
    local_tell_ok: Counter,
    local_tell_error: Counter,
    ask_ok: Counter,
    ask_error: Counter,
    tell_reliable: [Counter; 4],
    ask_errors: [Counter; 3],
    deferred: Counter,
    message_types: Arc<MessageTypeLabels>,
}

impl ScopeMetrics {
    fn new(tenant_id: &str, namespace: &str) -> Self {
        let counter = |name: &'static str| {
            metrics::counter!(name,
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string()
            )
        };
        let tell = |outcome: &'static str| {
            metrics::counter!("plexspaces_actor_registry_tell_total",
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string(),
                "outcome" => outcome
            )
        };
        let ask = |outcome: &'static str| {
            metrics::counter!("plexspaces_actor_ref_ask_total",
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string(),
                "outcome" => outcome
            )
        };
        let tell_reliable = |outcome: &'static str| {
            metrics::counter!("plexspaces_actor_tell_reliable_total",
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string(),
                "outcome" => outcome
            )
        };
        let ask_error = |reason: &'static str| {
            metrics::counter!("plexspaces_actor_ask_errors_total",
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string(),
                "reason" => reason
            )
        };
        Self {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            routed: counter("plexspaces_actor_messages_routed_total"),
            routing_seen: std::sync::atomic::AtomicU32::new(0),
            routing_duration: metrics::histogram!("plexspaces_actor_message_routing_duration_seconds",
                "tenant_id" => tenant_id.to_string(),
                "namespace" => namespace.to_string()
            ),
            local_tell_ok: tell("ok"),
            local_tell_error: tell("error"),
            ask_ok: ask("ok"),
            ask_error: ask("error"),
            tell_reliable: [
                tell_reliable("direct"),
                tell_reliable("outbox"),
                tell_reliable("failed"),
                tell_reliable("rejected_local_full"),
            ],
            ask_errors: [
                ask_error("dispatch"),
                ask_error("channel_closed"),
                ask_error("timeout"),
            ],
            deferred: counter("plexspaces_actor_deferred_to_successor_total"),
            message_types: Arc::default(),
        }
    }

    /// Tenant label of this scope's series.
    #[cfg(test)]
    pub(crate) fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Namespace label of this scope's series.
    #[cfg(test)]
    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The message types admitted as labels in this scope.
    pub(crate) fn message_types(&self) -> Arc<MessageTypeLabels> {
        Arc::clone(&self.message_types)
    }

    /// Counts one routed message and records how long its delivery took.
    pub(crate) fn record_routed(&self, started: Option<std::time::Instant>) {
        self.routed.increment(1);
        if let Some(started) = started {
            self.routing_duration.record(started.elapsed().as_secs_f64());
        }
    }

    /// Starts the routing clock for the first delivery of the scope and one in
    /// [`ROUTING_SAMPLE_EVERY`] after it. The count stays exact; the clock reads and the
    /// histogram write of every delivery cost more than the enqueue they time.
    pub(crate) fn start_routing_clock(&self) -> Option<std::time::Instant> {
        let seen = self
            .routing_seen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (seen % ROUTING_SAMPLE_EVERY == 0).then(std::time::Instant::now)
    }

    /// Counts the outcome of one `ActorRef::ask`.
    pub(crate) fn record_ask(&self, ok: bool) {
        if ok {
            self.ask_ok.increment(1);
        } else {
            self.ask_error.increment(1);
        }
    }

    /// Counts the outcome of one registry-level tell.
    pub(super) fn record_tell(&self, ok: bool) {
        if ok {
            self.local_tell_ok.increment(1);
        } else {
            self.local_tell_error.increment(1);
        }
    }

    /// Counts one `tell_reliable` call by delivery path.
    pub(super) fn record_tell_reliable(&self, outcome: TellReliableOutcome) {
        self.tell_reliable[outcome as usize].increment(1);
    }

    /// Counts one message that a draining virtual actor refused and that was queued for its
    /// next incarnation.
    pub(super) fn record_deferred(&self) {
        self.deferred.increment(1);
    }

    /// Counts one failed registry-level ask by cause.
    pub(super) fn record_ask_failure(&self, failure: AskFailure) {
        self.ask_errors[failure as usize].increment(1);
    }

    /// Counts one failed delivery by its closed reason label (error path, so the key is built
    /// per call).
    pub(crate) fn record_message_failed(&self, reason: &'static str) {
        metrics::counter!("plexspaces_actor_messages_failed_total",
            "tenant_id" => self.tenant_id.clone(),
            "namespace" => self.namespace.clone(),
            "reason" => reason
        )
        .increment(1);
    }
}

/// Routing handles per scope: admitted scopes get their own, all others share `other`.
pub(super) struct ScopedMetrics(BoundedScopes<ScopeMetrics>);

impl Default for ScopedMetrics {
    fn default() -> Self {
        Self(BoundedScopes::new(ScopeMetrics::new))
    }
}

impl ScopedMetrics {
    /// Handles for `namespace` of `tenant_id`: its own series if an actor of that scope was
    /// registered, else the shared `other` scope.
    pub(super) fn scope(&self, tenant_id: &str, namespace: &str) -> Arc<ScopeMetrics> {
        self.0.get(tenant_id, namespace)
    }

    /// Gives a scope its own series. Called when an actor of the scope registers.
    pub(super) fn admit(&self, tenant_id: &str, namespace: &str) {
        self.0.admit(tenant_id, namespace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metric_scopes::OTHER_SCOPE_LABEL;
    use crate::test_metrics::{keys, series_label_keys};

    #[test]
    fn registration_gives_a_scope_its_own_handles_and_unknown_scopes_share_other() {
        let cache = ScopedMetrics::default();
        cache.admit("t1", "ns");

        assert!(Arc::ptr_eq(
            &cache.scope("t1", "ns"),
            &cache.scope("t1", "ns")
        ));
        assert_eq!(cache.scope("t1", "ns").namespace(), "ns");
        let unknown = cache.scope("t1", "made-up");
        assert_eq!(
            (unknown.tenant_id(), unknown.namespace()),
            (OTHER_SCOPE_LABEL, OTHER_SCOPE_LABEL)
        );
        assert!(Arc::ptr_eq(&unknown, &cache.scope("t9", "other-made-up")));
    }

    #[test]
    fn message_type_labels_are_bounded_per_scope() {
        let labels = MessageTypeLabels::default();
        for n in 0..MAX_MESSAGE_TYPE_LABELS {
            assert!(labels.admit(&format!("type-{n}")));
        }
        assert!(!labels.admit("one-too-many"));
        assert!(labels.admit("type-0"), "an admitted type stays admitted");
    }

    #[test]
    fn routing_series_carry_exactly_tenant_namespace_and_a_closed_enum() {
        let series = series_label_keys(|| {
            let scope = ScopeMetrics::new("t1", "ns");
            scope.record_routed(Some(std::time::Instant::now()));
            scope.record_ask(true);
            scope.record_tell(false);
            scope.record_tell_reliable(TellReliableOutcome::Outbox);
            scope.record_ask_failure(AskFailure::Timeout);
            scope.record_message_failed("send_failed");
            scope.record_deferred();
        });

        let scope = keys(&["tenant_id", "namespace"]);
        let with = |extra: &str| keys(&["tenant_id", "namespace", extra]);
        assert_eq!(
            series["plexspaces_actor_messages_routed_total"],
            [scope.clone()]
        );
        assert_eq!(
            series["plexspaces_actor_message_routing_duration_seconds"],
            [scope]
        );
        assert_eq!(
            series["plexspaces_actor_registry_tell_total"],
            [with("outcome")]
        );
        assert_eq!(series["plexspaces_actor_ref_ask_total"], [with("outcome")]);
        assert_eq!(
            series["plexspaces_actor_tell_reliable_total"],
            [with("outcome")]
        );
        assert_eq!(
            series["plexspaces_actor_ask_errors_total"],
            [with("reason")]
        );
        assert_eq!(
            series["plexspaces_actor_messages_failed_total"],
            [with("reason")]
        );
        assert_eq!(
            series["plexspaces_actor_deferred_to_successor_total"],
            [keys(&["tenant_id", "namespace"])]
        );
    }
}

#[cfg(test)]
mod routing_clock_tests {
    use super::*;

    #[test]
    fn the_routing_clock_runs_for_the_first_delivery_and_one_in_sixty_four_after() {
        let scope = ScopeMetrics::new("t", "ns");
        let sampled = (0..128).filter(|_| scope.start_routing_clock().is_some()).count();
        assert_eq!(sampled, 2);
    }
}
