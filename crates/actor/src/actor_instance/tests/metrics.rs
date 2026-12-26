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

//! Tests of metric labels, the per-message handle cache and the struct-size guards.


use plexspaces_facet::FacetError;

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::metrics::{
    error_kind, facet_error_kind, report_facet_errors, ActorHotMetrics, ActorLabels,
};
use crate::actor_instance::process_message::report_after_method_error;
use crate::actor_instance::state::{ActorDiagnostics, ActorMutableState};
use crate::actor_registry::{MessageTypeLabels, MAX_MESSAGE_TYPE_LABELS, OTHER_MESSAGE_TYPE_LABEL};

fn labels() -> ActorLabels {
    let context = ActorContext::new(
        "node".to_string(),
        "tenant".to_string(),
        "ns".to_string(),
        Arc::new(crate::TestServiceLocatorStub::new()),
        None,
    );
    ActorLabels::new(&context)
}

fn hot_metrics() -> ActorHotMetrics {
    ActorHotMetrics::new(labels(), Arc::default())
}

/// Measured sizes on 64-bit targets plus 8 bytes of headroom; the README states the same
/// numbers. Growing past a budget means an inline field should be shared or boxed.
const MUTABLE_STATE_SIZE_BUDGET: usize = 56;
const INSTANCE_SIZE_BUDGET: usize = 208;
const DIAGNOSTICS_SIZE_BUDGET: usize = 128;

/// ActorMutableState must remain a compact value type: a large inline struct would negate the
/// benefit of grouping diagnostics behind one lock.
#[test]
fn actor_mutable_state_stack_size_is_compact() {
    let size = std::mem::size_of::<ActorMutableState>();
    assert!(
        size <= MUTABLE_STATE_SIZE_BUDGET,
        "ActorMutableState is {size} B, budget {MUTABLE_STATE_SIZE_BUDGET} B"
    );
}

/// ActorInstance is a thin handle: all heavy state is behind Arc or a box.
#[test]
fn actor_instance_stack_size_is_within_budget() {
    let size = std::mem::size_of::<ActorInstance>();
    assert!(
        size <= INSTANCE_SIZE_BUDGET,
        "ActorInstance is {size} B, budget {INSTANCE_SIZE_BUDGET} B"
    );
}

#[test]
fn diagnostics_allocation_holds_the_lock_and_the_timestamp() {
    let size = std::mem::size_of::<ActorDiagnostics>();
    assert!(
        size <= DIAGNOSTICS_SIZE_BUDGET,
        "ActorDiagnostics is {size} B, budget {DIAGNOSTICS_SIZE_BUDGET} B"
    );
}

#[test]
fn error_kind_keeps_only_the_variant_name() {
    let error = ActorError::BehaviorError("user-1234 exploded".to_string());

    assert_eq!(error_kind(&error), "BehaviorError");
    assert_eq!(
        error_kind(&"free text"),
        "unknown",
        "a value without a variant name never yields an empty label"
    );
}

#[test]
fn facet_error_kinds_are_a_closed_set() {
    let cases = [
        (FacetError::NotFound("x".into()), "not_found"),
        (
            FacetError::ConfigurationError("x".into()),
            "configuration_error",
        ),
        (FacetError::AlreadyAttached("x".into()), "already_attached"),
        (FacetError::InvalidConfig("x".into()), "invalid_config"),
        (
            FacetError::AttachmentFailed("x".into()),
            "attachment_failed",
        ),
        (
            FacetError::DetachmentFailed("x".into()),
            "detachment_failed",
        ),
        (
            FacetError::InterceptionFailed("x".into()),
            "interception_failed",
        ),
    ];
    for (error, kind) in cases {
        assert_eq!(facet_error_kind(&error), kind);
    }
}

#[test]
fn the_same_message_type_resolves_to_the_same_slot() {
    let mut hot = hot_metrics();

    let first = hot.slot("call");
    let other = hot.slot("cast");
    assert_ne!(first, other);
    assert_eq!(hot.slot("call"), first);
    assert_eq!(hot.label(first), "call");
    assert_eq!(hot.tracked_labels(), vec!["call", "cast"]);
}

#[test]
fn message_type_labels_are_bounded_per_scope_across_actors() {
    let scope = Arc::new(MessageTypeLabels::default());
    let mut first = ActorHotMetrics::new(labels(), Arc::clone(&scope));
    let mut second = ActorHotMetrics::new(labels(), Arc::clone(&scope));
    // The first actor uses up the scope's admitted types.
    for n in 0..MAX_MESSAGE_TYPE_LABELS {
        first.slot(&format!("type-{n}"));
    }

    let overflow = second.slot("only-the-second-actor-sends-this");
    assert_eq!(second.label(overflow), OTHER_MESSAGE_TYPE_LABEL);
    let shared = second.slot("type-3");
    assert_eq!(
        second.label(shared),
        "type-3",
        "types admitted by a sibling stay usable"
    );
    assert_eq!(
        second.tracked_labels(),
        vec![OTHER_MESSAGE_TYPE_LABEL, "type-3"]
    );
}

#[test]
fn message_type_labels_are_bounded_per_actor() {
    let mut hot = hot_metrics();
    for n in 0..MAX_MESSAGE_TYPE_LABELS {
        hot.slot(&format!("type-{n}"));
    }

    let known = hot.slot("type-0");
    assert_eq!(hot.label(known), "type-0");
    let overflow = hot.slot("brand-new");
    assert_eq!(hot.label(overflow), OTHER_MESSAGE_TYPE_LABEL);
    assert_eq!(
        hot.slot("another-new"),
        overflow,
        "all overflow types share one slot"
    );
    assert_eq!(hot.tracked_labels().len(), MAX_MESSAGE_TYPE_LABELS + 1);
}

#[test]
fn outcome_series_are_registered_on_first_use_under_the_bounded_label() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut hot = hot_metrics();
    for n in 0..MAX_MESSAGE_TYPE_LABELS {
        hot.slot(&format!("type-{n}"));
    }
    let known = hot.slot("type-0");
    let overflow = hot.slot("made-up-1");
    assert_eq!(hot.registered_outcomes(known), (false, false, false));

    hot.record_short_circuit(known);
    hot.record_short_circuit(overflow);
    let second_overflow = hot.slot("made-up-2");
    hot.record_short_circuit(second_overflow);
    hot.record_err(overflow);
    hot.record_ok(known, Some(std::time::Instant::now()));

    assert_eq!(hot.registered_outcomes(known), (true, false, true));
    assert_eq!(hot.registered_outcomes(overflow), (false, true, true));
    let short_circuit_series: Vec<_> = recorder
        .counters()
        .into_iter()
        .filter(|(name, _)| name == "plexspaces_actor_messages_short_circuited_total")
        .collect();
    assert_eq!(
        short_circuit_series.len(),
        2,
        "one series per bounded label"
    );
}

/// Every actor-loop series carries tenant and namespace plus a closed or bounded label; the
/// actor type and id (caller-chosen, unbounded) are never labels.
#[test]
fn actor_series_carry_exactly_the_documented_label_keys() {
    use crate::test_metrics::{keys, series_label_keys};

    let series = series_label_keys(|| {
        let labels = labels();
        labels
            .counter_with("plexspaces_actor_init_total", "outcome", "success")
            .increment(1);
        labels.record_transition("Creating", "Activating");
        report_facet_errors(
            &labels,
            &runtime_actor_id("worker"),
            "on_detach",
            &[FacetError::NotFound("f".into())],
        );

        let mut hot = hot_metrics();
        let slot = hot.slot("call");
        hot.count_received(slot);
        hot.count_ping();
        hot.record_ok(slot, Some(std::time::Instant::now()));
        hot.record_err(slot);
        hot.record_short_circuit(slot);
        hot.record_rejected(slot, "schema_validation", "invalid_argument");
        hot.record_processing_error(slot, "BehaviorError".to_string());
        hot.record_intercept_error(&FacetError::NotFound("f".into()));
    });

    let scope = keys(&["tenant_id", "namespace"]);
    let with = |extra: &[&str]| {
        let mut all = vec!["tenant_id", "namespace"];
        all.extend_from_slice(extra);
        keys(&all)
    };
    let expected = [
        ("plexspaces_actor_init_total", with(&["outcome"])),
        (
            "plexspaces_actor_state_transitions_total",
            with(&["from", "to"]),
        ),
        (
            "plexspaces_actor_facet_hook_errors_total",
            with(&["operation", "reason"]),
        ),
        (
            "plexspaces_actor_messages_received_total",
            with(&["message_type"]),
        ),
        (
            "plexspaces_actor_messages_processed_total",
            with(&["message_type", "outcome"]),
        ),
        (
            "plexspaces_actor_messages_short_circuited_total",
            with(&["message_type"]),
        ),
        (
            "plexspaces_actor_messages_rejected_total",
            with(&["facet", "code"]),
        ),
        (
            "plexspaces_actor_message_processing_errors_total",
            with(&["message_type", "reason"]),
        ),
        (
            "plexspaces_actor_facet_intercept_errors_total",
            with(&["reason"]),
        ),
        (
            "plexspaces_actor_message_processing_duration_seconds",
            scope.clone(),
        ),
        ("plexspaces_actor_ping_total", scope),
    ];
    assert_eq!(
        series.len(),
        expected.len(),
        "unexpected series: {:?}",
        series.keys()
    );
    for (name, key_set) in expected {
        assert_eq!(series[name], [key_set], "{name}");
    }
}

/// Facet errors after the handler ran are counted per tenant and namespace with a closed
/// `phase` label, never swallowed and never labelled by actor or error text.
#[test]
fn after_method_errors_are_counted_with_bounded_labels() {
    let id = runtime_actor_id("failing-after");
    let service_locator: Arc<dyn crate::ServiceLocator> =
        Arc::new(crate::TestServiceLocatorStub::new());
    let context = ActorContext::new(
        "test-node".to_string(),
        "tenant-a".to_string(),
        "ns-a".to_string(),
        service_locator,
        None,
    );
    let recorder = RegistrationRecorder::default();
    let error = FacetError::InterceptionFailed("journal down".to_string());

    metrics::with_local_recorder(&recorder, || {
        report_after_method_error(&id, &context, "deposit", "after_method", &error);
        report_after_method_error(&id, &context, "deposit", "on_error", &error);
    });

    assert_eq!(recorder.total(), 2);
    let counters = recorder.counters();
    assert!(!counters.is_empty());
    for (name, labels) in counters {
        assert_eq!(name, "plexspaces_actor_after_method_errors_total");
        let keys: Vec<&str> = labels.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys.len(), 3, "{keys:?}");
        assert!(
            keys.contains(&"tenant_id") && keys.contains(&"namespace") && keys.contains(&"phase")
        );
        assert!(labels
            .iter()
            .all(|(_, v)| !v.contains("journal down") && !v.contains("failing-after")));
    }
}

#[test]
fn the_latency_clock_runs_for_the_first_message_and_one_in_sixty_four_after() {
    let mut hot = ActorHotMetrics::new(labels(), Arc::default());
    let sampled = (0..128).filter(|_| hot.start_clock().is_some()).count();
    assert_eq!(sampled, 2);
    let mut fresh = ActorHotMetrics::new(labels(), Arc::default());
    assert!(fresh.start_clock().is_some(), "a single message is always measured");
}
