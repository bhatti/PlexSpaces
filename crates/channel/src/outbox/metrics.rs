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

//! Tenant scope and metric handles of the outbox limiter and relays.
//!
//! Every limiter and relay belongs to one `(tenant_id, namespace)` scope. The scope is read
//! once from the caller's `RequestContext` at construction (the context itself is never
//! retained) and labels the component's metrics, so one tenant's flow-control state and
//! series are never mixed with another's.
//!
//! ## Design
//! Metric handles are resolved once in the constructors: a recorded event is then a single
//! atomic operation, with no label allocation or recorder lookup on the delivery path. The
//! only labels are `tenant_id` and `namespace`, so cardinality is bounded by the number of
//! scopes that create an outbox component.
//!
//! Components of the same scope share their counters (the recorder returns the same series
//! for equal name and labels). Gauges are last-writer-wins, so scopes that run several
//! limiters or relays (the partitions of a `PartitionedOutboxRelay`) report the most recent
//! writer's value; the per-partition truth is in `PartitionedOutboxRelay::status`.

use crate::{ChannelError, ChannelResult};
use metrics::{Counter, Gauge};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::outbox::v1::OutboxScope;

/// Copies the tenant scope out of `ctx`, rejecting a context without a tenant.
///
/// An empty tenant would label metrics (and, for callers that key by scope, share state) under
/// the empty string, which is how tenant isolation silently fails; so it is a configuration
/// error rather than a default. `sender_id`s and other message fields are deliberately not
/// consulted: the scope is the identity of the component, not of a message.
pub(crate) fn scope_from_context(ctx: &RequestContext) -> ChannelResult<OutboxScope> {
    if ctx.tenant_id().is_empty() {
        return Err(ChannelError::InvalidConfiguration(
            "outbox scope: tenant_id must not be empty".to_string(),
        ));
    }
    Ok(OutboxScope {
        tenant_id: ctx.tenant_id().to_string(),
        namespace: ctx.namespace().to_string(),
    })
}

/// Metric handles of one [`ConcurrencyLimiter`](crate::outbox::ConcurrencyLimiter).
pub(crate) struct LimiterMetrics {
    pub(crate) acquire_rejected: Counter,
    pub(crate) success: Counter,
    pub(crate) rejection: Counter,
    pub(crate) in_flight: Gauge,
    pub(crate) current_limit: Gauge,
}

impl LimiterMetrics {
    pub(crate) fn new(scope: &OutboxScope) -> Self {
        let (t, n) = (scope.tenant_id.clone(), scope.namespace.clone());
        Self {
            acquire_rejected: metrics::counter!(
                "plexspaces_outbox_limiter_acquire_rejected_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            success: metrics::counter!(
                "plexspaces_outbox_limiter_success_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            rejection: metrics::counter!(
                "plexspaces_outbox_limiter_rejection_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            in_flight: metrics::gauge!(
                "plexspaces_outbox_limiter_in_flight",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            current_limit: metrics::gauge!(
                "plexspaces_outbox_limiter_current_limit",
                "tenant_id" => t, "namespace" => n
            ),
        }
    }
}

/// Metric handles of one [`OutboxRelay`](crate::outbox::OutboxRelay).
pub(crate) struct RelayMetrics {
    pub(crate) pending: Gauge,
    pub(crate) delivered: Counter,
    pub(crate) backpressure: Counter,
    pub(crate) errors: Counter,
    pub(crate) retries: Counter,
    pub(crate) dead_lettered: Counter,
    /// Claimed messages left undelivered because the batch outlived its share of the lease.
    pub(crate) lease_abandoned: Counter,
    /// Times the relay held its destination after a failed delivery to keep the order.
    pub(crate) holds: Counter,
    /// Claimed messages given back untouched (behind a failed delivery, or past the lease).
    pub(crate) released: Counter,
}

impl RelayMetrics {
    pub(crate) fn new(scope: &OutboxScope) -> Self {
        let (t, n) = (scope.tenant_id.clone(), scope.namespace.clone());
        Self {
            pending: metrics::gauge!(
                "plexspaces_outbox_relay_pending",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            delivered: metrics::counter!(
                "plexspaces_outbox_relay_delivered_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            backpressure: metrics::counter!(
                "plexspaces_outbox_relay_backpressure_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            errors: metrics::counter!(
                "plexspaces_outbox_relay_errors_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            retries: metrics::counter!(
                "plexspaces_outbox_relay_retries_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            dead_lettered: metrics::counter!(
                "plexspaces_outbox_relay_dead_lettered_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            lease_abandoned: metrics::counter!(
                "plexspaces_outbox_relay_lease_abandoned_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            holds: metrics::counter!(
                "plexspaces_outbox_relay_holds_total",
                "tenant_id" => t.clone(), "namespace" => n.clone()
            ),
            released: metrics::counter!(
                "plexspaces_outbox_relay_released_total",
                "tenant_id" => t, "namespace" => n
            ),
        }
    }
}
