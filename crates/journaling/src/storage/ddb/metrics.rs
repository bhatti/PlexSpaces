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

//! Duration histograms for the DynamoDB backend.
//!
//! ## Why
//! One histogram, `plexspaces_journaling_storage_duration_seconds`, with only closed-set
//! labels: `backend` (always `dynamodb`), `operation` (`append`, `replay`, `checkpoint`) and
//! `outcome` (`success`, `error`). The storage trait carries no tenant context, so there are
//! no `tenant_id`/`namespace` labels. Handles are resolved once at construction.

use metrics::Histogram;
use plexspaces_service_traits::JournalResult;
use std::future::Future;
use std::time::Instant;

const DURATION_METRIC: &str = "plexspaces_journaling_storage_duration_seconds";

/// Success/error histograms for one operation kind.
#[derive(Clone)]
pub(super) struct OperationTimer {
    success: Histogram,
    error: Histogram,
}

impl OperationTimer {
    fn new(operation: &'static str) -> Self {
        let histogram = |outcome: &'static str| {
            metrics::histogram!(
                DURATION_METRIC,
                "backend" => "dynamodb",
                "operation" => operation,
                "outcome" => outcome
            )
        };
        Self {
            success: histogram("success"),
            error: histogram("error"),
        }
    }

    /// Await `work` and record its duration under the matching outcome.
    pub(super) async fn time<T>(
        &self,
        work: impl Future<Output = JournalResult<T>>,
    ) -> JournalResult<T> {
        let start = Instant::now();
        let result = work.await;
        let histogram = if result.is_ok() {
            &self.success
        } else {
            &self.error
        };
        histogram.record(start.elapsed().as_secs_f64());
        result
    }
}

/// Timers for every instrumented operation kind.
#[derive(Clone)]
pub(super) struct DdbMetrics {
    pub(super) append: OperationTimer,
    pub(super) replay: OperationTimer,
    pub(super) checkpoint: OperationTimer,
}

impl DdbMetrics {
    pub(super) fn new() -> Self {
        Self {
            append: OperationTimer::new("append"),
            replay: OperationTimer::new("replay"),
            checkpoint: OperationTimer::new("checkpoint"),
        }
    }
}
