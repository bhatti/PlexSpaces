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

/// Whether and when a supervisor restarts a child after it exits.
///
/// Runtime view of the proto `RestartPolicy` (`ChildSpec.restart`) plus the parameters of
/// `ChildSpec.exponential_backoff`. `TryFrom<&ChildSpec>` builds it and
/// [`RestartPolicy::to_proto`] returns the proto kind.
///
/// # Examples
/// ```
/// use plexspaces_actor::RestartPolicy;
/// // Wait 100 ms before the first restart, then double the wait, up to 30 s.
/// let policy = RestartPolicy::ExponentialBackoff {
///     initial_delay_ms: 100,
///     max_delay_ms: 30_000,
///     factor: 2.0,
/// };
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RestartPolicy {
    /// Restart after any exit, normal or not.
    Permanent,
    /// Restart only after an abnormal exit (a failure).
    Transient,
    /// Never restart.
    Temporary,
    /// Restart after a delay that grows by `factor` on each restart.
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

        let config_error = |what: &str| {
            crate::supervisor::SupervisorError::ConfigError(format!(
                "Invalid {what} for child {:?}",
                child.actor_identity.as_ref().map(|i| i.name.as_str())
            ))
        };
        // Negative or overflowing durations are refused instead of wrapping
        let duration_ms = |d: &prost_types::Duration| -> Result<u64, Self::Error> {
            u64::try_from(d.seconds)
                .ok()
                .and_then(|seconds| seconds.checked_mul(1000))
                .and_then(|ms| ms.checked_add(u64::try_from(d.nanos).ok()? / 1_000_000))
                .ok_or_else(|| config_error("backoff delay"))
        };
        match Proto::try_from(child.restart) {
            Ok(Proto::RestartPolicyUnspecified) | Ok(Proto::RestartPolicyPermanent) => {
                Ok(RestartPolicy::Permanent)
            }
            Ok(Proto::RestartPolicyTransient) => Ok(RestartPolicy::Transient),
            Ok(Proto::RestartPolicyTemporary) => Ok(RestartPolicy::Temporary),
            Ok(Proto::RestartPolicyExponentialBackoff) => {
                let backoff = child.exponential_backoff.as_ref();
                let initial_delay_ms = match backoff.and_then(|b| b.initial_delay.as_ref()) {
                    Some(d) => duration_ms(d)?,
                    None => DEFAULT_BACKOFF_INITIAL_DELAY_MS,
                };
                let max_delay_ms = match backoff.and_then(|b| b.max_delay.as_ref()) {
                    Some(d) => duration_ms(d)?,
                    None => DEFAULT_BACKOFF_MAX_DELAY_MS,
                };
                // 0 is proto3 "unset"
                let factor = backoff
                    .map(|b| b.backoff_multiplier)
                    .filter(|factor| *factor != 0.0)
                    .unwrap_or(DEFAULT_BACKOFF_FACTOR);
                if !factor.is_finite() || factor < 1.0 {
                    return Err(config_error(
                        "backoff multiplier (must be finite and at least 1)",
                    ));
                }
                Ok(RestartPolicy::ExponentialBackoff {
                    initial_delay_ms,
                    max_delay_ms,
                    factor,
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

/// Delay in ms before restart number `restart_count`: `initial * factor^count`, capped at `max`.
pub(crate) fn calculate_backoff_delay(
    restart_count: u32,
    initial_delay_ms: u64,
    max_delay_ms: u64,
    factor: f64,
) -> u64 {
    let delay = initial_delay_ms as f64 * factor.powi(restart_count as i32);
    delay.min(max_delay_ms as f64) as u64
}
