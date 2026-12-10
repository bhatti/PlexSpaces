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

//! Application metrics: the stored snapshot, tracked actor and supervisor counts, and the
//! bounded `tenant_id`/`namespace` gauges published from them.
//!
//! Gauge series are keyed by the scope `(tenant, application)`, so two tenants deploying the
//! same name never share or overwrite a series (unless both fold into `__other__`, where the
//! gauge reads the sum).

use super::state::{not_found, AppKey, ApplicationManagerImpl};
use crate::{Application, ApplicationError};
use plexspaces_actor::ScopeLabels;
use plexspaces_common::RequestContext;
use std::collections::HashMap;
use std::sync::Arc;

/// Per-application gauges, in the order of the values kept in `published_gauges`.
pub(super) const GAUGE_NAMES: [&str; 5] = [
    "plexspaces_application_tracked_actors",
    "plexspaces_application_tracked_supervisors",
    "plexspaces_application_message_count_snapshot",
    "plexspaces_application_error_count_snapshot",
    "plexspaces_application_uptime_seconds_snapshot",
];

/// The actor total of a metrics report: its `total` entry, else the sum of the per-kind counts
/// (saturating), capped at `u32::MAX` for the manager's tracked count. A wrapped sum or a
/// truncating cast would make a huge report look like an idle application.
fn actor_total(actor_counts: &std::collections::HashMap<String, u64>) -> u32 {
    let total = actor_counts
        .get("total")
        .copied()
        .unwrap_or_else(|| actor_counts.values().fold(0u64, |a, b| a.saturating_add(*b)));
    u32::try_from(total).unwrap_or(u32::MAX)
}

impl ApplicationManagerImpl {
    pub(super) fn default_application_metrics(
        tracked_actor_count: u32,
        tracked_supervisor_count: u32,
        uptime_seconds: u64,
    ) -> plexspaces_proto::application::v1::ApplicationMetrics {
        let mut actor_counts = HashMap::new();
        if tracked_actor_count > 0 {
            actor_counts.insert("total".to_string(), u64::from(tracked_actor_count));
        }

        plexspaces_proto::application::v1::ApplicationMetrics {
            actor_counts,
            supervisor_count: tracked_supervisor_count,
            uptime_seconds,
            message_count: 0,
            error_count: 0,
            counter_metrics: HashMap::new(),
            latency_totals_ms: HashMap::new(),
            latency_max_ms: HashMap::new(),
            latency_samples: HashMap::new(),
        }
    }

    fn sync_tracked_counts_into_metrics(
        metrics: &mut plexspaces_proto::application::v1::ApplicationMetrics,
        tracked_actor_count: u32,
        tracked_supervisor_count: u32,
    ) {
        metrics.supervisor_count = tracked_supervisor_count;
        if tracked_actor_count > 0 {
            metrics
                .actor_counts
                .insert("total".to_string(), u64::from(tracked_actor_count));
        } else {
            metrics.actor_counts.remove("total");
        }
    }

    fn merge_u64_maps(
        target: &mut HashMap<String, u64>,
        delta: &HashMap<String, u64>,
        merge: impl Fn(u64, u64) -> u64,
    ) {
        for (key, value) in delta {
            let entry = target.entry(key.clone()).or_insert(0);
            *entry = merge(*entry, *value);
        }
    }

    fn merge_application_metrics_in_place(
        target: &mut plexspaces_proto::application::v1::ApplicationMetrics,
        delta: &plexspaces_proto::application::v1::ApplicationMetrics,
    ) {
        Self::merge_u64_maps(&mut target.actor_counts, &delta.actor_counts, |a, b| a.saturating_add(b));
        target.supervisor_count = target.supervisor_count.max(delta.supervisor_count);
        target.uptime_seconds = target.uptime_seconds.max(delta.uptime_seconds);
        target.message_count = target.message_count.saturating_add(delta.message_count);
        target.error_count = target.error_count.saturating_add(delta.error_count);
        Self::merge_u64_maps(
            &mut target.counter_metrics,
            &delta.counter_metrics,
            |a, b| a.saturating_add(b),
        );
        Self::merge_u64_maps(
            &mut target.latency_totals_ms,
            &delta.latency_totals_ms,
            |a, b| a.saturating_add(b),
        );
        Self::merge_u64_maps(&mut target.latency_max_ms, &delta.latency_max_ms, |a, b| {
            a.max(b)
        });
        Self::merge_u64_maps(
            &mut target.latency_samples,
            &delta.latency_samples,
            |a, b| a.saturating_add(b),
        );
    }

    /// Metric labels of an application. The application name is caller input, so only
    /// applications admitted at registration get their own series; the rest share `__other__`.
    pub(super) fn scope(&self, key: &AppKey) -> Arc<ScopeLabels> {
        self.metric_scopes.get(&key.tenant_id, &key.name)
    }

    /// Gives a registered application's scope its own series in the node's metrics service
    /// (a separate set from `metric_scopes`, which only labels this manager's lifecycle
    /// metrics). Registration is the trusted point: the tenant is the verified deployer's.
    pub(super) fn admit_metrics_service_scope(&self, key: &AppKey) {
        if let Some(admission) = self.metric_admission.get() {
            admission.admit_scope(&key.tenant_id, &key.name);
        }
    }

    /// Publishes the supervisor-tree outcomes an application recorded during start or stop.
    pub(super) fn emit_lifecycle_report(&self, scope: &ScopeLabels, app: &dyn Application) {
        if let Some(report) = app.take_lifecycle_report() {
            report.emit(&scope.tenant_id, &scope.namespace);
        }
    }

    /// Publishes an application's gauges. Applications that fold into one label set share its
    /// series, so each gauge moves by the change from this application's last published value
    /// (and the label set reads the sum) instead of being overwritten by whichever app emitted last.
    fn emit_application_metrics_snapshot(
        &self,
        key: &AppKey,
        metrics: &plexspaces_proto::application::v1::ApplicationMetrics,
    ) {
        let actor_count = metrics
            .actor_counts
            .get("total")
            .copied()
            .unwrap_or_else(|| metrics.actor_counts.values().fold(0u64, |a, b| a.saturating_add(*b)));
        let current = [
            actor_count as f64,
            metrics.supervisor_count as f64,
            metrics.message_count as f64,
            metrics.error_count as f64,
            metrics.uptime_seconds as f64,
        ];
        let mut published = self
            .published_gauges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = published.insert(key.clone(), current).unwrap_or([0.0; GAUGE_NAMES.len()]);
        self.add_gauge_deltas(key, |i| current[i] - previous[i]);
    }

    /// Withdraws an unregistered application's contribution from the gauges.
    pub(super) fn retract_application_gauges(&self, key: &AppKey) {
        let mut published = self
            .published_gauges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = published.remove(key) {
            self.add_gauge_deltas(key, |i| -previous[i]);
        }
    }

    fn add_gauge_deltas(&self, key: &AppKey, delta: impl Fn(usize) -> f64) {
        let scope = self.scope(key);
        for (i, name) in GAUGE_NAMES.iter().enumerate() {
            metrics::gauge!(
                *name,
                "tenant_id" => scope.tenant_id.clone(),
                "namespace" => scope.namespace.clone()
            )
            .increment(delta(i));
        }
    }

    pub(super) fn emit_tracked_counts(
        &self,
        key: &AppKey,
        tracked_actor_count: u32,
        tracked_supervisor_count: u32,
        uptime_seconds: u64,
    ) {
        let snapshot = Self::default_application_metrics(
            tracked_actor_count,
            tracked_supervisor_count,
            uptime_seconds,
        );
        self.emit_application_metrics_snapshot(key, &snapshot);
    }

    /// Update application metrics
    ///
    /// ## Purpose
    /// Update metrics for a running application.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    /// * `metrics` - Updated metrics
    ///
    pub async fn update_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
        metrics: plexspaces_proto::application::v1::ApplicationMetrics,
    ) -> Result<(), ApplicationError> {
        let key = Self::key(ctx, name);
        let mut apps = self.applications.write().await;

        let instance = apps.get_mut(&key).ok_or_else(|| not_found(name))?;

        // Update tracked counts from metrics
        let old_supervisor_count = instance.tracked_supervisor_count;
        let old_actor_count = instance.tracked_actor_count;
        instance.tracked_actor_count = actor_total(&metrics.actor_counts);
        instance.tracked_supervisor_count = metrics.supervisor_count;
        let mut stored_metrics = metrics.clone();
        Self::sync_tracked_counts_into_metrics(
            &mut stored_metrics,
            instance.tracked_actor_count,
            instance.tracked_supervisor_count,
        );
        instance.metrics = Some(stored_metrics.clone());
        self.emit_application_metrics_snapshot(&key, &stored_metrics);

        // Log metrics update
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                application = %name,
                actor_count = instance.tracked_actor_count,
                supervisor_count = stored_metrics.supervisor_count,
                uptime_seconds = stored_metrics.uptime_seconds,
                message_count = stored_metrics.message_count,
                error_count = stored_metrics.error_count,
                actor_count_changed = old_actor_count != instance.tracked_actor_count,
                supervisor_count_changed = old_supervisor_count != stored_metrics.supervisor_count,
                "Application metrics updated"
            );
        }

        Ok(())
    }

    /// Merge node-local application metrics into the stored snapshot.
    pub async fn merge_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
        metrics: plexspaces_proto::application::v1::ApplicationMetrics,
    ) -> Result<plexspaces_proto::application::v1::ApplicationMetrics, ApplicationError> {
        let key = Self::key(ctx, name);
        let mut apps = self.applications.write().await;
        let instance = apps.get_mut(&key).ok_or_else(|| not_found(name))?;

        let uptime_seconds = if let Some(started_at) = instance.started_at {
            started_at.elapsed().as_secs()
        } else {
            instance.deployed_at.elapsed().unwrap_or_default().as_secs()
        };
        let mut stored_metrics = instance.metrics.clone().unwrap_or_else(|| {
            Self::default_application_metrics(
                instance.tracked_actor_count,
                instance.tracked_supervisor_count,
                uptime_seconds,
            )
        });
        Self::merge_application_metrics_in_place(&mut stored_metrics, &metrics);
        stored_metrics.uptime_seconds = uptime_seconds;
        instance.tracked_actor_count = actor_total(&stored_metrics.actor_counts);
        Self::sync_tracked_counts_into_metrics(
            &mut stored_metrics,
            instance.tracked_actor_count,
            instance.tracked_supervisor_count,
        );
        instance.metrics = Some(stored_metrics.clone());
        self.emit_application_metrics_snapshot(&key, &stored_metrics);
        Ok(stored_metrics)
    }

    /// Update tracked actor count for an application
    ///
    /// ## Purpose
    /// Updates the tracked actor count for metrics reporting.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    /// * `actor_count` - New actor count
    pub async fn update_actor_count(
        &self,
        ctx: &RequestContext,
        name: &str,
        actor_count: u32,
    ) -> Result<(), ApplicationError> {
        let key = Self::key(ctx, name);
        let mut apps = self.applications.write().await;
        let instance = apps.get_mut(&key).ok_or_else(|| not_found(name))?;

        let old_count = instance.tracked_actor_count;
        instance.tracked_actor_count = actor_count;

        // Update metrics if they exist
        if let Some(ref mut metrics) = instance.metrics {
            Self::sync_tracked_counts_into_metrics(
                metrics,
                instance.tracked_actor_count,
                instance.tracked_supervisor_count,
            );
        }

        // Log metrics update
        if old_count != actor_count && tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                application = %name,
                old_count = old_count,
                new_count = actor_count,
                "Actor count updated"
            );
        }

        let uptime_seconds = instance
            .metrics
            .as_ref()
            .map(|metrics| metrics.uptime_seconds)
            .unwrap_or(0);
        self.emit_tracked_counts(
            &key,
            instance.tracked_actor_count,
            instance.tracked_supervisor_count,
            uptime_seconds,
        );

        Ok(())
    }

    /// Update tracked supervisor count for an application
    ///
    /// ## Purpose
    /// Updates the tracked supervisor count for metrics reporting.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    /// * `supervisor_count` - New supervisor count
    pub async fn update_supervisor_count(
        &self,
        ctx: &RequestContext,
        name: &str,
        supervisor_count: u32,
    ) -> Result<(), ApplicationError> {
        let key = Self::key(ctx, name);
        let mut apps = self.applications.write().await;
        let instance = apps.get_mut(&key).ok_or_else(|| not_found(name))?;

        let old_count = instance.tracked_supervisor_count;
        instance.tracked_supervisor_count = supervisor_count;

        // Update metrics if they exist
        if let Some(ref mut metrics) = instance.metrics {
            Self::sync_tracked_counts_into_metrics(
                metrics,
                instance.tracked_actor_count,
                instance.tracked_supervisor_count,
            );
        }

        // Log metrics update
        if old_count != supervisor_count && tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                application = %name,
                old_count = old_count,
                new_count = supervisor_count,
                "Supervisor count updated"
            );
        }

        let uptime_seconds = instance
            .metrics
            .as_ref()
            .map(|metrics| metrics.uptime_seconds)
            .unwrap_or(0);
        self.emit_tracked_counts(
            &key,
            instance.tracked_actor_count,
            instance.tracked_supervisor_count,
            uptime_seconds,
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::actor_total;
    use std::collections::HashMap;

    #[test]
    fn the_actor_total_prefers_its_entry_and_never_wraps_or_truncates() {
        let counts = |pairs: &[(&str, u64)]| -> HashMap<String, u64> {
            pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
        };
        assert_eq!(actor_total(&counts(&[("total", 7), ("worker", 99)])), 7);
        assert_eq!(actor_total(&counts(&[("a", 2), ("b", 3)])), 5);
        assert_eq!(actor_total(&counts(&[("a", u64::MAX), ("b", 1)])), u32::MAX, "sum saturates");
        assert_eq!(actor_total(&counts(&[("total", u64::from(u32::MAX) + 1)])), u32::MAX);
        assert_eq!(actor_total(&HashMap::new()), 0);
    }
}
