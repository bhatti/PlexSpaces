// SPDX-License-Identifier: AGPL-3.0-or-later

//! Supervisor-tree outcomes of an application's start and stop.
//!
//! The application manager owns metric emission because only it knows the bounded
//! `tenant_id`/`namespace` scope of an application; an application reports what happened
//! here and the manager publishes it once.

use std::time::Duration;

/// Outcome of one supervisor-tree phase (initialisation or shutdown).
#[derive(Debug, Clone, PartialEq)]
pub struct PhaseOutcome {
    /// Wall-clock time the phase took.
    pub duration: Duration,
    /// Closed-enum error code when the phase failed, `None` on success.
    pub error_type: Option<&'static str>,
}

/// Supervisor-tree outcomes recorded by the most recent start and stop.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleReport {
    /// Supervisor-tree initialisation; `None` when the spec has no supervisor.
    pub tree_init: Option<PhaseOutcome>,
    /// Root supervisor shutdown; `None` when no supervisor was running.
    pub tree_shutdown: Option<PhaseOutcome>,
}

impl LifecycleReport {
    /// Publishes the report under the caller's bounded scope labels, so each outcome is
    /// counted once and per-application names never become label values.
    pub fn emit(&self, tenant_id: &str, namespace: &str) {
        if let Some(init) = &self.tree_init {
            emit_phase("supervisor_tree_init", init, tenant_id, namespace);
        }
        if let Some(shutdown) = &self.tree_shutdown {
            emit_phase("supervisor_shutdown", shutdown, tenant_id, namespace);
        }
    }
}

fn emit_phase(phase: &'static str, outcome: &PhaseOutcome, tenant_id: &str, namespace: &str) {
    let tenant_id = tenant_id.to_string();
    let namespace = namespace.to_string();
    metrics::counter!(
        format!("plexspaces_application_{phase}_total"),
        "tenant_id" => tenant_id.clone(),
        "namespace" => namespace.clone()
    )
    .increment(1);
    metrics::histogram!(
        format!("plexspaces_application_{phase}_duration_seconds"),
        "tenant_id" => tenant_id.clone(),
        "namespace" => namespace.clone()
    )
    .record(outcome.duration.as_secs_f64());
    match outcome.error_type {
        Some(error_type) => metrics::counter!(
            format!("plexspaces_application_{phase}_errors_total"),
            "tenant_id" => tenant_id,
            "namespace" => namespace,
            "error_type" => error_type
        )
        .increment(1),
        None if phase == "supervisor_tree_init" => metrics::counter!(
            "plexspaces_application_supervisor_tree_init_success_total",
            "tenant_id" => tenant_id,
            "namespace" => namespace
        )
        .increment(1),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_recorder::{with_gauge_recorder, GaugeRecorder};

    fn outcome(error_type: Option<&'static str>) -> PhaseOutcome {
        PhaseOutcome {
            duration: Duration::from_millis(5),
            error_type,
        }
    }

    #[test]
    fn emit_counts_each_phase_once_under_the_given_scope() {
        let recorder = GaugeRecorder::default();
        let report = LifecycleReport {
            tree_init: Some(outcome(None)),
            tree_shutdown: Some(outcome(None)),
        };

        with_gauge_recorder(&recorder, async { report.emit("t1", "app-a") });

        for name in [
            "plexspaces_application_supervisor_tree_init_total",
            "plexspaces_application_supervisor_tree_init_success_total",
            "plexspaces_application_supervisor_shutdown_total",
        ] {
            assert_eq!(recorder.counter(name, "t1", "app-a"), Some(1.0), "{name}");
        }
        assert_eq!(
            recorder.counter(
                "plexspaces_application_supervisor_tree_init_errors_total",
                "t1",
                "app-a"
            ),
            None
        );
    }

    #[test]
    fn emit_reports_failures_as_errors_not_successes() {
        let recorder = GaugeRecorder::default();
        let report = LifecycleReport {
            tree_init: Some(outcome(Some("ERROR_CODE_INTERNAL"))),
            tree_shutdown: Some(outcome(Some("ERROR_CODE_INTERNAL"))),
        };

        with_gauge_recorder(&recorder, async { report.emit("t1", "app-a") });

        assert_eq!(
            recorder.counter(
                "plexspaces_application_supervisor_tree_init_errors_total",
                "t1",
                "app-a"
            ),
            Some(1.0)
        );
        assert_eq!(
            recorder.counter(
                "plexspaces_application_supervisor_shutdown_errors_total",
                "t1",
                "app-a"
            ),
            Some(1.0)
        );
        assert_eq!(
            recorder.counter(
                "plexspaces_application_supervisor_tree_init_success_total",
                "t1",
                "app-a"
            ),
            None
        );
    }

    #[test]
    fn empty_report_emits_nothing() {
        let recorder = GaugeRecorder::default();
        with_gauge_recorder(&recorder, async {
            LifecycleReport::default().emit("t1", "app-a")
        });
        assert_eq!(
            recorder.counter(
                "plexspaces_application_supervisor_tree_init_total",
                "t1",
                "app-a"
            ),
            None
        );
    }
}
