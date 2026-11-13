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

//! Test double shared by the other services' tests (compiled only for tests).

use std::sync::Mutex;

/// A metrics service that only records the scopes admitted to it, for tests of the trusted
/// points that admit scopes.
#[derive(Default)]
pub(crate) struct RecordingMetricsAccess {
    admitted: Mutex<Vec<(String, String)>>,
}

impl RecordingMetricsAccess {
    /// The scopes admitted so far, in order.
    pub(crate) fn admitted(&self) -> Vec<(String, String)> {
        self.admitted.lock().unwrap().clone()
    }
}

impl plexspaces_actor::MetricScopeAdmission for RecordingMetricsAccess {
    fn admit_scope(&self, tenant_id: &str, namespace: &str) {
        self.admitted
            .lock()
            .unwrap()
            .push((tenant_id.to_string(), namespace.to_string()));
    }
}

#[async_trait::async_trait]
impl plexspaces_actor::MetricsServiceAccess for RecordingMetricsAccess {
    async fn export_prometheus_text(&self) -> String {
        String::new()
    }
}
