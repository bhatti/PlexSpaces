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

//! Tests of the pure decisions behind restarts.

use plexspaces_proto::supervision::v1::SupervisorStats;

use super::child_restart::should_restart_transient;
use super::failure::adapted_strategy;
use super::policy::{calculate_backoff_delay, RestartPolicy};
use super::supervisor_restart::{restart_action_for, RestartAction};
use crate::supervisor::SupervisionStrategy;
use crate::ExitReason;

#[test]
fn a_transient_child_restarts_only_after_abnormal_exits() {
    assert!(!should_restart_transient(Some(&ExitReason::Normal)));
    assert!(!should_restart_transient(Some(&ExitReason::Shutdown)));
    assert!(should_restart_transient(Some(&ExitReason::Killed)));
    assert!(should_restart_transient(Some(&ExitReason::Error(
        "x".into()
    ))));
}

#[test]
fn a_transient_child_with_an_unknown_reason_is_restarted() {
    assert!(should_restart_transient(None));
}

#[test]
fn a_linked_exit_is_abnormal_only_when_the_linked_reason_was() {
    let linked = |reason| ExitReason::Linked {
        actor_id: "peer//worker::ns@node".to_string(),
        reason: Box::new(reason),
    };
    assert!(!should_restart_transient(Some(&linked(ExitReason::Normal))));
    assert!(!should_restart_transient(Some(&linked(
        ExitReason::Shutdown
    ))));
    assert!(should_restart_transient(Some(&linked(ExitReason::Killed))));
    assert!(should_restart_transient(Some(&linked(ExitReason::Error(
        "y".into()
    )))));
}

#[test]
fn restart_action_follows_the_policy() {
    assert_eq!(
        restart_action_for(&RestartPolicy::Temporary, 1),
        RestartAction::Skip
    );
    assert_eq!(
        restart_action_for(&RestartPolicy::Permanent, 3),
        RestartAction::Restart {
            delay_ms: 0,
            restart_count: 3
        }
    );
    assert_eq!(
        restart_action_for(&RestartPolicy::Transient, 2),
        RestartAction::Restart {
            delay_ms: 0,
            restart_count: 2
        }
    );
}

#[test]
fn backoff_restart_action_delays_by_the_count_and_caps_at_the_maximum() {
    let policy = RestartPolicy::ExponentialBackoff {
        initial_delay_ms: 100,
        max_delay_ms: 1_000,
        factor: 2.0,
    };
    assert_eq!(
        restart_action_for(&policy, 2),
        RestartAction::Restart {
            delay_ms: 400,
            restart_count: 2
        }
    );
    assert_eq!(
        restart_action_for(&policy, 10),
        RestartAction::Restart {
            delay_ms: 1_000,
            restart_count: 10
        }
    );
}

fn stats(failed: u32, successful: u32) -> SupervisorStats {
    SupervisorStats {
        failed_restarts: failed.into(),
        successful_restarts: successful.into(),
        ..Default::default()
    }
}

fn one_for_one() -> SupervisionStrategy {
    SupervisionStrategy::OneForOne {
        max_restarts: 5,
        within_seconds: 30,
    }
}

#[test]
fn the_strategy_adapts_to_one_for_all_when_failures_dominate() {
    let adapted = adapted_strategy(&stats(5, 2), &one_for_one()).expect("adapts");
    assert!(matches!(
        adapted,
        SupervisionStrategy::OneForAll {
            max_restarts: 5,
            within_seconds: 30
        }
    ));
}

#[test]
fn the_strategy_is_kept_when_failures_do_not_dominate() {
    assert!(adapted_strategy(&stats(4, 2), &one_for_one()).is_none());
    assert!(adapted_strategy(&stats(0, 0), &one_for_one()).is_none());
}

#[test]
fn only_one_for_one_is_replaced() {
    let rest_for_one = SupervisionStrategy::RestForOne {
        max_restarts: 1,
        within_seconds: 1,
    };
    assert!(adapted_strategy(&stats(9, 1), &rest_for_one).is_none());
}

#[test]
fn test_backoff_calculation() {
    assert_eq!(calculate_backoff_delay(0, 100, 10000, 2.0), 100);
    assert_eq!(calculate_backoff_delay(1, 100, 10000, 2.0), 200);
    assert_eq!(calculate_backoff_delay(2, 100, 10000, 2.0), 400);
    assert_eq!(calculate_backoff_delay(10, 100, 10000, 2.0), 10000); // Capped at max
}
