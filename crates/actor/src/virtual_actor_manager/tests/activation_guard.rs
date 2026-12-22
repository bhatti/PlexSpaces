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

//! Tests of the single-flight activation guard.

use std::time::Duration;

use super::common::{create_test_manager, scope, test_actor_id, test_ctx};
use crate::virtual_actor_manager::ActivationAttempt;

fn winner(attempt: ActivationAttempt) -> crate::virtual_actor_manager::ActivationGuard {
    match attempt {
        ActivationAttempt::Winner(guard) => guard,
        ActivationAttempt::InFlight(_) => panic!("expected to win the activation"),
    }
}

fn waiter(attempt: ActivationAttempt) -> crate::virtual_actor_manager::ActivationWait {
    match attempt {
        ActivationAttempt::InFlight(wait) => wait,
        ActivationAttempt::Winner(_) => panic!("expected the activation to be in flight"),
    }
}

/// The winner releases between the loser's acquire and its wait. A bare `Notify` loses that
/// wakeup and the loser waits forever; the wait must observe the release instead.
#[tokio::test]
async fn a_release_before_the_wait_starts_is_not_lost() {
    let manager = create_test_manager().await;
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();
    let ctx = test_ctx();
    let id = test_actor_id("a1");

    let guard = winner(manager.try_acquire_activation(&ctx, &id));
    let wait = waiter(manager.try_acquire_activation(&ctx, &id));
    drop(guard);

    let outcome =
        tokio::time::timeout(Duration::from_secs(1), wait.wait(Duration::from_secs(30))).await;
    assert!(
        matches!(outcome, Ok(Ok(()))),
        "the wait must return as soon as the guard was released: {outcome:?}"
    );
}

#[tokio::test]
async fn a_waiter_wakes_when_the_winner_releases() {
    let manager = std::sync::Arc::new(create_test_manager().await);
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();
    let ctx = test_ctx();
    let id = test_actor_id("a1");

    let guard = winner(manager.try_acquire_activation(&ctx, &id));
    let wait = waiter(manager.try_acquire_activation(&ctx, &id));
    let waiting = tokio::spawn(wait.wait(Duration::from_secs(30)));
    drop(guard);

    assert!(waiting.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_stuck_activation_times_out_with_a_clear_error() {
    let manager = create_test_manager().await;
    // Paused only after setup: the SQLite connect of the object registry needs real time.
    tokio::time::pause();
    let ctx = test_ctx();
    let id = test_actor_id("a1");

    let _guard = winner(manager.try_acquire_activation(&ctx, &id));
    let wait = waiter(manager.try_acquire_activation(&ctx, &id));

    let error = wait.wait(Duration::from_secs(30)).await.unwrap_err();

    assert_eq!(error.timeout, Duration::from_secs(30));
    assert!(error.to_string().contains(&id.to_string()), "{error}");
}

#[tokio::test]
async fn dropping_the_guard_lets_the_next_caller_win() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let id = test_actor_id("a1");

    drop(winner(manager.try_acquire_activation(&ctx, &id)));

    assert!(matches!(
        manager.try_acquire_activation(&ctx, &id),
        ActivationAttempt::Winner(_)
    ));
}

#[tokio::test]
async fn the_same_actor_id_in_two_tenants_activates_independently() {
    let manager = create_test_manager().await;
    let id = test_actor_id("a1");

    let _a = winner(manager.try_acquire_activation(&scope("tenant-a"), &id));
    let _b = winner(manager.try_acquire_activation(&scope("tenant-b"), &id));
}
