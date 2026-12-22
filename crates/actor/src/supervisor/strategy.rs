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

//! The runtime supervision strategy and its construction from the proto spec.

use serde::{Deserialize, Serialize};

use super::SupervisorError;

/// How a supervisor reacts when a child fails, with the restart-intensity limit.
///
/// The proto `SupervisorSpec` is the contract; `TryFrom<&SupervisorSpec>` builds this enum.
/// It carries the `max_restarts` / `within_seconds` limit the supervisor checks on each failure.
///
/// # Examples
/// ```
/// use plexspaces_actor::SupervisionStrategy;
/// // Allow 3 restarts per 60 seconds, then give up and escalate.
/// let strategy = SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 };
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SupervisionStrategy {
    /// Restart only the failed child.
    OneForOne {
        /// Maximum number of restarts allowed within the time window.
        max_restarts: u32,
        /// Time window in seconds for counting restarts.
        within_seconds: u64,
    },
    /// Restart every child when one fails.
    OneForAll {
        /// Maximum number of restarts allowed within the time window.
        max_restarts: u32,
        /// Time window in seconds for counting restarts.
        within_seconds: u64,
    },
    /// Restart the failed child and every child started after it.
    RestForOne {
        /// Maximum number of restarts allowed within the time window.
        max_restarts: u32,
        /// Time window in seconds for counting restarts.
        within_seconds: u64,
    },
    /// Uses `initial_strategy`, and switches a one-for-one to one-for-all when failed restarts
    /// outnumber successful ones more than two to one.
    Adaptive {
        /// The strategy currently applied; replaced when the supervisor adapts.
        initial_strategy: Box<SupervisionStrategy>,
        /// Carried through adaptations; the current adaptation rule does not read it.
        learning_rate: f64,
    },
}

impl SupervisionStrategy {
    /// The restart budget: at most `max_restarts` restarts within a rolling window of
    /// `within_seconds` (that of the initial strategy for an adaptive one).
    pub(super) fn restart_budget(&self) -> (u32, u64) {
        match self {
            Self::OneForOne {
                max_restarts,
                within_seconds,
            }
            | Self::OneForAll {
                max_restarts,
                within_seconds,
            }
            | Self::RestForOne {
                max_restarts,
                within_seconds,
            } => (*max_restarts, *within_seconds),
            Self::Adaptive {
                initial_strategy, ..
            } => initial_strategy.restart_budget(),
        }
    }

    /// The rolling window in which restarts count against the restart budget.
    pub(super) fn restart_window(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.restart_budget().1)
    }
}

/// Restart-intensity window applied when `SupervisorSpec.max_restart_window` is unset.
const DEFAULT_RESTART_WINDOW_SECS: u64 = 60;

/// Longest restart-intensity window accepted (one hour, the bound the application manager uses).
const MAX_RESTART_WINDOW_SECS: i64 = 3600;

/// Learning rate applied when `SupervisorSpec.adaptive` is unset.
const DEFAULT_ADAPTIVE_LEARNING_RATE: f64 = 0.1;

/// Builds the runtime strategy from its proto spec, which is the single source of truth.
///
/// `SIMPLE_ONE_FOR_ONE` maps to `OneForOne`: the pool-of-identical-workers distinction lives in
/// the `ChildSpec` template, not in the runtime strategy.
impl TryFrom<&plexspaces_proto::supervision::v1::SupervisorSpec> for SupervisionStrategy {
    type Error = SupervisorError;

    fn try_from(
        spec: &plexspaces_proto::supervision::v1::SupervisorSpec,
    ) -> Result<Self, Self::Error> {
        use plexspaces_proto::supervision::v1::SupervisionStrategy as Proto;

        let max_restarts = spec.max_restarts;
        // A zero window empties the restart log on every crash (the budget never trips) and a
        // negative one wraps to a window that never expires, so both are refused.
        let within_seconds = match spec.max_restart_window.as_ref() {
            None => DEFAULT_RESTART_WINDOW_SECS,
            Some(d) if (1..=MAX_RESTART_WINDOW_SECS).contains(&d.seconds) => d.seconds as u64,
            Some(d) => {
                return Err(SupervisorError::ConfigError(format!(
                    "max_restart_window must be 1 to {MAX_RESTART_WINDOW_SECS} seconds, got {}",
                    d.seconds
                )))
            }
        };
        let one_for_one = || SupervisionStrategy::OneForOne {
            max_restarts,
            within_seconds,
        };

        match Proto::try_from(spec.strategy) {
            Ok(Proto::SupervisionStrategyUnspecified)
            | Ok(Proto::SupervisionStrategyOneForOne)
            | Ok(Proto::SupervisionStrategySimpleOneForOne) => Ok(one_for_one()),
            Ok(Proto::SupervisionStrategyOneForAll) => Ok(SupervisionStrategy::OneForAll {
                max_restarts,
                within_seconds,
            }),
            Ok(Proto::SupervisionStrategyRestForOne) => Ok(SupervisionStrategy::RestForOne {
                max_restarts,
                within_seconds,
            }),
            Ok(Proto::SupervisionStrategyAdaptive) => Ok(SupervisionStrategy::Adaptive {
                initial_strategy: Box::new(one_for_one()),
                learning_rate: spec
                    .adaptive
                    .as_ref()
                    .map_or(DEFAULT_ADAPTIVE_LEARNING_RATE, |a| a.learning_rate),
            }),
            Err(_) => Err(SupervisorError::ConfigError(format!(
                "Unknown supervision strategy: {}",
                spec.strategy
            ))),
        }
    }
}
