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

//! Read side of the metrics service: turns Prometheus exposition text into [`Metric`] samples
//! and filters them by name pattern and labels (`GetMetrics`, dashboard views).

use std::borrow::Cow;
use std::collections::HashMap;

use plexspaces_proto::metrics::v1::metric::Value as MetricValue;
use plexspaces_proto::metrics::v1::Metric;
use prost_types::Timestamp;

pub(crate) fn metric_name_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return name.starts_with(prefix);
    }
    if let Some(suffix) = pattern.strip_prefix('*') {
        return name.ends_with(suffix);
    }
    name == pattern
}

fn labels_match_filter(labels: &HashMap<String, String>, filter: &HashMap<String, String>) -> bool {
    filter
        .iter()
        .all(|(k, v)| labels.get(k).map(|lv| lv == v).unwrap_or(false))
}

fn split_prometheus_metric_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if let Some(pos) = line.rfind('}') {
        let after = line[pos + 1..].trim_start();
        let v = after.split_whitespace().next()?;
        return Some((line.get(..=pos)?, v));
    }
    let mut it = line.split_whitespace();
    let left = it.next()?;
    let v = it.next()?;
    Some((left, v))
}

/// Parse Prometheus exposition text into simple counter/gauge [`Metric`] values (skips histogram buckets).
pub(crate) fn parse_prometheus_text(
    text: &str,
    name_pat: &str,
    label_filter: &HashMap<String, String>,
) -> Vec<Metric> {
    text.lines()
        .filter_map(parse_sample_line)
        .filter(|(name, labels, _)| {
            !(name.ends_with("_bucket") || name.ends_with("_sum") || name.ends_with("_count"))
                && metric_name_matches(name_pat, name)
                && labels_match_filter(labels, label_filter)
        })
        .map(|(name, labels, value)| Metric {
            name,
            labels,
            timestamp: Some(Timestamp {
                seconds: time_now_secs(),
                nanos: 0,
            }),
            value: Some(MetricValue::GaugeValue(value)),
        })
        .collect()
}

/// One exposition sample line split into its metric name, the text between the braces (when it
/// has labels) and its value; `None` for comments, blank lines, `NaN` and anything that does
/// not parse.
fn split_sample(line: &str) -> Option<(&str, Option<&str>, f64)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (left, value_str) = split_prometheus_metric_line(line)?;
    let value_str = value_str.trim();
    if value_str == "NaN" {
        return None;
    }
    let value = value_str.parse::<f64>().ok()?;
    let left = left.trim();
    let Some(open) = left.find('{') else {
        return Some((left, None, value));
    };
    let rest = left.get(open..)?;
    let close = rest.rfind('}')?;
    Some((&left[..open], Some(&rest[1..close]), value))
}

/// One exposition sample line as `(name, labels, value)`; `None` for comments, blank lines,
/// `NaN` and anything that does not parse.
fn parse_sample_line(line: &str) -> Option<(String, HashMap<String, String>, f64)> {
    let (name, label_src, value) = split_sample(line)?;
    let labels = label_src.map(parse_labels).unwrap_or_default();
    Some((name.to_string(), labels, value))
}

/// Calls `visit(key, value)` for each `k="v",...` pair between the braces of a sample line, in
/// order. A value is borrowed from the text unless it holds an escape.
///
/// Quote-aware: label values are caller-influenced (`RecordMetric`), so a value holding
/// `",tenant_id="` must stay inside its own label rather than forge a `tenant_id` pair that
/// tenant filtering would then trust.
fn visit_labels<'a>(label_src: &'a str, mut visit: impl FnMut(&'a str, Cow<'a, str>)) {
    let mut rest = label_src.trim();
    while let Some((key, after_eq)) = rest.split_once('=') {
        let Some(body) = after_eq.trim_start().strip_prefix('"') else {
            break;
        };
        let mut closing = None;
        let mut escaped = false;
        for (index, c) in body.char_indices() {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => {
                    closing = Some(index);
                    break;
                }
                (false, _) => {}
            }
        }
        let Some(closing) = closing else {
            break;
        };
        let raw = &body[..closing];
        let value = if raw.contains('\\') {
            Cow::Owned(unescape_label_value(raw))
        } else {
            Cow::Borrowed(raw)
        };
        visit(key.trim(), value);
        rest = body[closing + 1..]
            .trim_start()
            .trim_start_matches(',')
            .trim_start();
    }
}

/// `raw` with `\n` read as a newline and every other `\x` as `x`.
fn unescape_label_value(raw: &str) -> String {
    let mut value = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            value.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => value.push('\n'),
            Some(escaped) => value.push(escaped),
            None => break,
        }
    }
    value
}

/// The `k="v",...` pairs between the braces of a sample line. The first occurrence of a key
/// wins.
fn parse_labels(label_src: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    visit_labels(label_src, |key, value| {
        labels
            .entry(key.to_string())
            .or_insert_with(|| value.into_owned());
    });
    labels
}

/// The scope of one sample line, borrowed from the line: its metric name and the values of its
/// `tenant_id` and `namespace` labels (the first occurrence of each).
struct SeriesScope<'a> {
    name: &'a str,
    tenant: Option<Cow<'a, str>>,
    namespace: Option<Cow<'a, str>>,
}

/// The scope of a sample line, without building its whole label map; `None` where
/// [`split_sample`] is.
fn series_scope(line: &str) -> Option<SeriesScope<'_>> {
    let (name, label_src, _) = split_sample(line)?;
    let (mut tenant, mut namespace) = (None, None);
    if let Some(label_src) = label_src {
        visit_labels(label_src, |key, value| match key {
            TENANT_LABEL if tenant.is_none() => tenant = Some(value),
            NAMESPACE_LABEL if namespace.is_none() => namespace = Some(value),
            _ => {}
        });
    }
    Some(SeriesScope {
        name,
        tenant,
        namespace,
    })
}

/// Which series of the node's exposition a caller may read.
///
/// The Prometheus recorder is node-wide, so its output mixes every tenant's series (labelled
/// `tenant_id`) with node-level series that carry no tenant. A tenant sees exactly its own
/// labelled series; the unlabelled node-level ones (topology, process, aggregate counters) and
/// other tenants' are for the system scope only. A caller whose grant lists only some of its
/// tenant's namespaces sees, of the tenant's series, those labelled with one of them.
///
/// Decision: ONE rule decides this for `MetricsService.GetMetrics`, the dashboard metric views
/// and `GET /metrics` (they build the value with [`MetricsVisibility::of_caller`] or
/// [`MetricsVisibility::of_grant`] and apply it with [`restrict`](Self::restrict),
/// [`filter_metrics`](Self::filter_metrics) and [`filter_text`](Self::filter_text)). Rejected
/// alternative: each reader filtering on its own (the rules would drift, and a peer dashboard
/// asks other nodes with delegated calls that carry the wildcard grant, so the filter has to
/// run where the rows are shown as well as where they are produced).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetricsVisibility {
    /// Every series (the system scope, or a node without authentication).
    All,
    /// Only series labelled with this `tenant_id`: every namespace of the tenant (an admin, a
    /// holder of the wildcard grant, or a node without authentication).
    Tenant(String),
    /// Only this tenant's series that are labelled with one of the `allowed` namespaces, plus
    /// the tenant's user series (`RecordMetric`), which are tenant-wide and carry no namespace
    /// label. Any other series of the tenant without a namespace label is hidden: it may
    /// aggregate namespaces the caller was not granted (fail closed). `allowed` may be empty (a
    /// token with no grant sees only the user series).
    Namespaces {
        /// The caller's tenant.
        tenant: String,
        /// The namespaces the caller's grant lists.
        allowed: Vec<String>,
    },
}

/// Label that names the owning tenant of a series.
const TENANT_LABEL: &str = "tenant_id";

/// Label that names the namespace of a series.
const NAMESPACE_LABEL: &str = "namespace";

impl MetricsVisibility {
    /// The visibility of a caller holding the grant `held` (everything when `admin`) in
    /// `tenant`: the whole tenant for whoever may name the empty namespace (the wildcard, an
    /// admin), else the listed namespaces. Derived from the one grant rule through
    /// `plexspaces_common::namespaces_grant_lists`.
    ///
    /// `None` for an empty `tenant`: a verified token always names its tenant, and
    /// `Tenant("")` would match the series that carry an empty `tenant_id` label, which no
    /// tenant owns. Rejected alternative: returning the value anyway (the empty tenant would
    /// read as a tenant).
    pub fn of_grant(tenant: &str, held: &[String], admin: bool) -> Option<Self> {
        if tenant.is_empty() {
            return None;
        }
        Some(
            match plexspaces_common::namespaces_grant_lists(held, admin) {
                None => Self::Tenant(tenant.to_string()),
                Some(allowed) => Self::Namespaces {
                    tenant: tenant.to_string(),
                    allowed,
                },
            },
        )
    }

    /// The visibility of an authorized request context: everything for the system scope and for
    /// a node without authentication, else the caller's tenant narrowed by
    /// `listable_namespaces` (the list rule shared with the other tenant-wide reads).
    ///
    /// Decision: a context that is not authenticated (`auth_enabled` false) sees every series,
    /// exactly like `GET /metrics` and the dashboard on such a node: there is no tenant identity
    /// to protect, and a request without a tenant carries the no-auth tenant, whose own series
    /// would otherwise be all it saw. Rejected alternative: the no-auth tenant's series only
    /// (the same recorder would show different series on `GetMetrics` and on `/metrics`).
    pub fn of_caller(caller: &plexspaces_actor::RequestContext) -> Self {
        use plexspaces_actor::grpc_request_context::listable_namespaces;
        use plexspaces_actor::RequestContextExt;
        if !caller.auth_enabled || caller.is_system_admin() {
            return Self::All;
        }
        match listable_namespaces(caller) {
            None => Self::Tenant(caller.tenant_id().to_string()),
            Some(allowed) => Self::Namespaces {
                tenant: caller.tenant_id().to_string(),
                allowed,
            },
        }
    }

    /// `filter` narrowed to what this caller may see. A tenant's own `tenant_id` constraint
    /// replaces any the caller supplied, so a filter cannot name another tenant. The namespaces
    /// of [`Self::Namespaces`] are a set, which a label filter cannot express: they are applied
    /// by [`filter_metrics`](Self::filter_metrics) and [`filter_text`](Self::filter_text).
    pub fn restrict(&self, mut filter: HashMap<String, String>) -> HashMap<String, String> {
        if let Self::Tenant(tenant) | Self::Namespaces { tenant, .. } = self {
            filter.insert(TENANT_LABEL.to_string(), tenant.clone());
        }
        filter
    }

    /// `PermissionDenied` when `filter` names a namespace this caller's grant does not list. A
    /// request that asks for a namespace it may not see is denied (identical for a namespace
    /// with and without series), not answered with an empty result.
    ///
    /// # Errors
    /// `PermissionDenied` with the shared namespace-denial text.
    pub fn authorize_filter(&self, filter: &HashMap<String, String>) -> Result<(), tonic::Status> {
        if let (Self::Namespaces { allowed, .. }, Some(asked)) = (self, filter.get(NAMESPACE_LABEL))
        {
            if !allowed.contains(asked) {
                return Err(tonic::Status::permission_denied(
                    plexspaces_common::RequestContextError::NamespaceNotAllowed.to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Whether the series `name` whose `tenant_id` and `namespace` labels are `tenant` and
    /// `namespace` (`None` when the series has none) is visible to this caller.
    fn admits(&self, name: &str, tenant: Option<&str>, namespace: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Tenant(owner) => tenant == Some(owner.as_str()),
            Self::Namespaces {
                tenant: owner,
                allowed,
            } => {
                tenant == Some(owner.as_str())
                    && match namespace {
                        Some(namespace) => allowed.iter().any(|held| held == namespace),
                        None => name.starts_with(super::user_series::USER_METRIC_PREFIX),
                    }
            }
        }
    }

    /// `metrics` reduced to the samples this caller may see.
    pub fn filter_metrics(&self, metrics: Vec<Metric>) -> Vec<Metric> {
        metrics
            .into_iter()
            .filter(|metric| {
                self.admits(
                    &metric.name,
                    metric.labels.get(TENANT_LABEL).map(String::as_str),
                    metric.labels.get(NAMESPACE_LABEL).map(String::as_str),
                )
            })
            .collect()
    }

    /// The exposition `text` reduced to what this caller may see; the text itself, unchanged and
    /// not copied, when the caller sees everything.
    ///
    /// `# HELP`/`# TYPE` lines are kept only for families that still have a sample, so the
    /// output names no metric the caller has no series of.
    pub fn filter_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if matches!(self, Self::All) {
            return Cow::Borrowed(text);
        }
        let mut out = String::new();
        let mut pending: HashMap<&str, Vec<&str>> = HashMap::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(comment) = trimmed.strip_prefix('#') {
                let mut words = comment.split_whitespace();
                if matches!(words.next(), Some("HELP" | "TYPE")) {
                    if let Some(family) = words.next() {
                        pending.entry(family).or_default().push(line);
                    }
                }
                continue;
            }
            let Some(series) = series_scope(trimmed) else {
                continue;
            };
            let name = series.name;
            if !self.admits(name, series.tenant.as_deref(), series.namespace.as_deref()) {
                continue;
            }
            let family = ["_bucket", "_sum", "_count"]
                .iter()
                .find_map(|suffix| {
                    name.strip_suffix(suffix)
                        .filter(|f| pending.contains_key(f))
                })
                .unwrap_or(name);
            if let Some(comments) = pending.remove(family) {
                for comment in comments {
                    out.push_str(comment);
                    out.push('\n');
                }
            }
            out.push_str(line);
            out.push('\n');
        }
        Cow::Owned(out)
    }
}

fn time_now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
