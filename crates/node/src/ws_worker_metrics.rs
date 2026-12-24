// SPDX-License-Identifier: AGPL-3.0-or-later
//! Metrics of thin workers, served by their leader.
//!
//! A worker listens on no port, so it pushes its Prometheus text over its session
//! (`WsMetricsReport`); the leader keeps the latest report per session in its [`WsRegistry`] and
//! appends it to its own exposition with a `thin_node` label. Appending happens before the
//! visibility filter of the `/metrics` route, so one rule decides what a caller sees.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_actor::{MetricScopeAdmission, MetricsServiceAccess};

use crate::ws_registry::WsRegistry;

/// The label every series of a worker carries on its leader, naming the worker's session.
pub const THIN_NODE_LABEL: &str = "thin_node";

/// Adds `thin_node="{node_id}"` to every sample line of `text` and drops the comment lines: the
/// leader's own exposition already declares the families the worker shares with it, and a second
/// `# TYPE` for one family is invalid.
pub fn label_series(text: &str, node_id: &str) -> String {
    let label = format!(
        "{THIN_NODE_LABEL}=\"{}\"",
        node_id.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let mut out = String::with_capacity(text.len() + text.lines().count() * (label.len() + 2));
    for line in text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let name_end = line.find(['{', ' ']).unwrap_or(line.len());
        out.push_str(&line[..name_end]);
        match line[name_end..].strip_prefix('{') {
            Some(rest) if rest.starts_with('}') => {
                out.push_str(&format!("{{{label}{rest}"));
            }
            Some(rest) => out.push_str(&format!("{{{label},{rest}")),
            None => out.push_str(&format!("{{{label}}}{}", &line[name_end..])),
        }
        out.push('\n');
    }
    out
}

/// A leader's metrics service that also exposes the workers' series.
pub struct WithWorkerMetrics {
    inner: Arc<dyn MetricsServiceAccess>,
    registry: Arc<WsRegistry>,
}

impl WithWorkerMetrics {
    /// Wraps `inner`; the workers' reports come from `registry`.
    pub fn new(inner: Arc<dyn MetricsServiceAccess>, registry: Arc<WsRegistry>) -> Self {
        Self { inner, registry }
    }
}

impl MetricScopeAdmission for WithWorkerMetrics {
    fn admit_scope(&self, tenant_id: &str, namespace: &str) {
        self.inner.admit_scope(tenant_id, namespace);
    }
}

#[async_trait]
impl MetricsServiceAccess for WithWorkerMetrics {
    async fn export_prometheus_text(&self) -> String {
        let mut text = self.inner.export_prometheus_text().await;
        for (node_id, report) in self.registry.worker_metrics() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&label_series(&report, &node_id));
        }
        text
    }

    fn has_builtin_recorder(&self) -> bool {
        self.inner.has_builtin_recorder()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sample_gets_the_label_and_comments_are_dropped() {
        let text = "# HELP a x\n# TYPE a counter\na 3\nb{k=\"v\"} 4\nc{} 5\nd_bucket{le=\"+Inf\"} 6\n";
        let out = label_series(text, "thin:t:w1");
        assert_eq!(
            out,
            "a{thin_node=\"thin:t:w1\"} 3\n\
             b{thin_node=\"thin:t:w1\",k=\"v\"} 4\n\
             c{thin_node=\"thin:t:w1\"} 5\n\
             d_bucket{thin_node=\"thin:t:w1\",le=\"+Inf\"} 6\n"
        );
    }

    #[test]
    fn the_visibility_filter_hides_worker_series_that_carry_no_tenant_label() {
        use plexspaces_services::metrics_service::MetricsVisibility;
        let worker = "node_uptime 9\nactors{tenant_id=\"acme\",namespace=\"ns1\"} 2\nactors{tenant_id=\"other\",namespace=\"ns1\"} 5\n";
        let text = label_series(worker, "thin:acme:w1");

        let tenant = MetricsVisibility::Tenant("acme".into()).filter_text(&text);
        assert!(tenant.contains("tenant_id=\"acme\""), "{tenant}");
        assert!(!tenant.contains("node_uptime"), "{tenant}");
        assert!(!tenant.contains("\"other\""), "{tenant}");

        let narrow = MetricsVisibility::Namespaces {
            tenant: "acme".into(),
            allowed: vec!["ns2".into()],
        }
        .filter_text(&text);
        assert!(narrow.trim().is_empty(), "{narrow}");

        assert_eq!(MetricsVisibility::All.filter_text(&text), text);
    }

    #[test]
    fn a_node_id_cannot_break_out_of_the_label() {
        let out = label_series("a 1\n", "x\"y\\z");
        assert_eq!(out, "a{thin_node=\"x\\\"y\\\\z\"} 1\n");
    }
}
