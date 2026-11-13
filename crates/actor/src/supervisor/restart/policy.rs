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

//! The restart policy of a child and the exponential backoff delay.

use serde::{Deserialize, Serialize};

/// Runtime view of the proto `RestartPolicy` enum (`ChildSpec.restart`) plus the exponential
/// backoff parameters of `ChildSpec.exponential_backoff`; `TryFrom<&ChildSpec>` builds it and
/// [`RestartPolicy::to_proto`] returns the proto kind.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RestartPolicy {
    /// Always restart
    Permanent,
    /// Restart only on abnormal exit
    Transient,
    /// Never restart
    Temporary,
    /// Exponential backoff
    ExponentialBackoff {
        /// Initial delay in milliseconds before the first restart attempt.
        initial_delay_ms: u64,
        /// Maximum delay in milliseconds between restart attempts.
        max_delay_ms: u64,
        /// Multiplier applied to the delay after each restart.
        factor: f64,
    },
}

/// Backoff defaults applied when a child selects `EXPONENTIAL_BACKOFF` without parameters.
const DEFAULT_BACKOFF_INITIAL_DELAY_MS: u64 = 100;
const DEFAULT_BACKOFF_MAX_DELAY_MS: u64 = 30_000;
const DEFAULT_BACKOFF_FACTOR: f64 = 2.0;

/// Builds the runtime policy from a proto `ChildSpec`, which is the single source of truth.
impl TryFrom<&plexspaces_proto::supervision::v1::ChildSpec> for RestartPolicy {
    type Error = crate::supervisor::SupervisorError;

    fn try_from(child: &plexspaces_proto::supervision::v1::ChildSpec) -> Result<Self, Self::Error> {
        use plexspaces_proto::supervision::v1::RestartPolicy as Proto;

        let duration_ms =
            |d: &prost_types::Duration| (d.seconds as u64) * 1000 + (d.nanos as u64) / 1_000_000;
        match Proto::try_from(child.restart) {
            Ok(Proto::RestartPolicyUnspecified) | Ok(Proto::RestartPolicyPermanent) => {
                Ok(RestartPolicy::Permanent)
            }
            Ok(Proto::RestartPolicyTransient) => Ok(RestartPolicy::Transient),
            Ok(Proto::RestartPolicyTemporary) => Ok(RestartPolicy::Temporary),
            Ok(Proto::RestartPolicyExponentialBackoff) => {
                let backoff = child.exponential_backoff.as_ref();
                Ok(RestartPolicy::ExponentialBackoff {
                    initial_delay_ms: backoff
                        .and_then(|b| b.initial_delay.as_ref())
                        .map_or(DEFAULT_BACKOFF_INITIAL_DELAY_MS, duration_ms),
                    max_delay_ms: backoff
                        .and_then(|b| b.max_delay.as_ref())
                        .map_or(DEFAULT_BACKOFF_MAX_DELAY_MS, duration_ms),
                    factor: backoff.map_or(DEFAULT_BACKOFF_FACTOR, |b| b.backoff_multiplier),
                })
            }
            Err(_) => Err(crate::supervisor::SupervisorError::ConfigError(format!(
                "Unknown restart policy for child {:?}: {}",
                child.actor_identity.as_ref().map(|i| i.name.as_str()),
                child.restart
            ))),
        }
    }
}

impl RestartPolicy {
    /// Proto policy kind for building a `ChildSpec`. Backoff parameters are not part of the kind;
    /// `EXPONENTIAL_BACKOFF` restarts like `PERMANENT` in the `ChildSpec` path.
    pub fn to_proto(&self) -> plexspaces_proto::supervision::v1::RestartPolicy {
        use plexspaces_proto::supervision::v1::RestartPolicy as Proto;
        match self {
            RestartPolicy::Permanent => Proto::RestartPolicyPermanent,
            RestartPolicy::Transient => Proto::RestartPolicyTransient,
            RestartPolicy::Temporary => Proto::RestartPolicyTemporary,
            RestartPolicy::ExponentialBackoff { .. } => Proto::RestartPolicyExponentialBackoff,
        }
    }
}

/// Calculate exponential backoff delay
pub(crate) fn calculate_backoff_delay(
    restart_count: u32,
    initial_delay_ms: u64,
    max_delay_ms: u64,
    factor: f64,
) -> u64 {
    let delay = initial_delay_ms as f64 * factor.powi(restart_count as i32);
    delay.min(max_delay_ms as f64) as u64
}
