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

//! Admission control for `RecordMetric`: name and label validation, and the registry that caps
//! the series a tenant (and the node) may create.

use std::collections::{HashMap, HashSet};

use tonic::Status;

/// Registry of the series `RecordMetric` created, so a tenant cannot mint unbounded series or
/// crowd out the other tenants, and a metric name keeps a single type (the exposition format
/// allows one `TYPE` per name).
#[derive(Default)]
pub(super) struct UserSeries {
    pub(super) by_tenant: HashMap<String, HashSet<String>>,
    /// Keyed by `(tenant, metric name)`: the type of a name is only checked within one tenant,
    /// so a tenant neither blocks nor learns about another tenant's metrics.
    pub(super) kinds: HashMap<(String, String), &'static str>,
    pub(super) total: usize,
}

impl UserSeries {
    /// Admits the series `key` of metric `name` (a `kind` of `counter` or `gauge`) for `tenant`.
    pub(super) fn admit(
        &mut self,
        tenant: &str,
        kind: &'static str,
        name: &str,
        key: &str,
    ) -> Result<(), Status> {
        let kind_key = (tenant.to_string(), name.to_string());
        if let Some(existing) = self.kinds.get(&kind_key) {
            if *existing != kind {
                return Err(Status::failed_precondition(format!(
                    "metric `{name}` is already recorded as a {existing}"
                )));
            }
        }
        let tenant_series = self.by_tenant.get(tenant);
        if tenant_series.is_some_and(|series| series.contains(key)) {
            return Ok(());
        }
        // Checked before the tenant gets a map entry, so refused requests allocate nothing.
        if self.total >= MAX_USER_METRIC_SERIES
            || tenant_series.map_or(0, HashSet::len) >= MAX_USER_METRIC_SERIES_PER_TENANT
        {
            return Err(Status::resource_exhausted(format!(
                "at most {MAX_USER_METRIC_SERIES_PER_TENANT} distinct user metric series per tenant \
                 and {MAX_USER_METRIC_SERIES} per node are accepted"
            )));
        }
        self.by_tenant
            .entry(tenant.to_string())
            .or_default()
            .insert(key.to_string());
        self.kinds.insert(kind_key, kind);
        self.total += 1;
        Ok(())
    }
}

/// Most distinct series that `RecordMetric` may create over the life of the node.
pub const MAX_USER_METRIC_SERIES: usize = 1024;

/// Most distinct series that `RecordMetric` may create for one tenant.
pub const MAX_USER_METRIC_SERIES_PER_TENANT: usize = 128;

/// Most labels on a user metric.
const MAX_USER_METRIC_LABELS: usize = 4;

/// Prefix of every metric recorded through `RecordMetric`. Names the framework itself uses
/// start with `plexspaces_` and are reserved, so a caller can neither forge nor pollute them.
pub(super) const USER_METRIC_PREFIX: &str = "plexspaces_user_";

/// Label keys the framework sets itself; callers cannot supply them.
const RESERVED_LABEL_KEYS: [&str; 3] = ["tenant_id", "namespace", "node_id"];

/// Whether `s` is a snake-case identifier of at most 64 characters.
fn is_identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Validates a caller-supplied metric into its exported name, its labels (sorted, so the same
/// series always has the same key) and the series key.
pub(super) fn user_metric(
    tenant_id: &str,
    name: &str,
    labels: &HashMap<String, String>,
) -> Result<(String, Vec<metrics::Label>, String), Status> {
    if name.starts_with("plexspaces_") {
        return Err(Status::invalid_argument(
            "metric names starting with `plexspaces_` are reserved",
        ));
    }
    if !is_identifier(name) {
        return Err(Status::invalid_argument(
            "metric.name must be a snake-case identifier of at most 64 characters",
        ));
    }
    if labels.len() > MAX_USER_METRIC_LABELS {
        return Err(Status::invalid_argument(format!(
            "at most {MAX_USER_METRIC_LABELS} labels are accepted"
        )));
    }
    let mut pairs: Vec<(&String, &String)> = labels.iter().collect();
    pairs.sort();
    for (key, value) in &pairs {
        if !is_identifier(key) || RESERVED_LABEL_KEYS.contains(&key.as_str()) {
            return Err(Status::invalid_argument(format!(
                "label key `{key}` is not allowed"
            )));
        }
        if value.len() > 64 {
            return Err(Status::invalid_argument(format!(
                "label `{key}` value is longer than 64 characters"
            )));
        }
    }
    let exported = format!("{USER_METRIC_PREFIX}{name}");
    let key = format!("{exported}{pairs:?}");
    // The tenant label keeps tenants' series apart: one cannot overwrite another's value.
    let labels = std::iter::once(metrics::Label::new("tenant_id", tenant_id.to_string()))
        .chain(
            pairs
                .into_iter()
                .map(|(k, v)| metrics::Label::new(k.clone(), v.clone())),
        )
        .collect();
    Ok((exported, labels, key))
}
