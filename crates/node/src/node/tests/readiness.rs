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

//! `Node::wait_ready` against the startup state, driven from the outside. Nothing here waits for
//! time: a waiter is released by the state change under test, and "still waiting" is observed by
//! polling the wait once.

use super::support::*;
use std::time::Duration;

const HANG_GUARD: Duration = Duration::from_secs(30);

fn bare_node() -> Arc<Node> {
    Arc::new(Node::new(
        NodeId::new("readiness-node"),
        crate::node::default_node_config(),
    ))
}

/// Whether `wait_ready` is still waiting when polled once.
async fn is_waiting(node: &Node) -> bool {
    tokio::select! {
        biased;
        _ = node.wait_ready() => false,
        () = std::future::ready(()) => true,
    }
}

/// The waiter's result, with a hang guard so a lost wake-up fails the test instead of hanging it.
async fn resolved(waiter: tokio::task::JoinHandle<Result<(), NodeError>>) -> Result<(), NodeError> {
    tokio::time::timeout(HANG_GUARD, waiter)
        .await
        .expect("wait_ready must be released")
        .expect("the waiter task must not panic")
}

fn spawn_waiter(node: &Arc<Node>) -> tokio::task::JoinHandle<Result<(), NodeError>> {
    let node = node.clone();
    tokio::spawn(async move { node.wait_ready().await })
}

fn not_ready_reason(result: Result<(), NodeError>) -> String {
    match result {
        Err(NodeError::NotReady(reason)) => reason,
        other => panic!("expected NotReady, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn wait_ready_waits_while_starting_and_resolves_when_the_node_serves() {
    let node = bare_node();
    assert!(
        is_waiting(&node).await,
        "a node that has not started is not ready"
    );
    let waiter = spawn_waiter(&node);

    node.mark_ready();

    assert!(resolved(waiter).await.is_ok());
    assert!(
        node.wait_ready().await.is_ok(),
        "a later caller sees the node ready at once"
    );
}

#[tokio::test(start_paused = true)]
async fn wait_ready_errors_with_the_reason_when_startup_ends_without_serving() {
    let node = bare_node();
    let waiter = spawn_waiter(&node);

    node.end_startup("startup failed: bad listen address");

    assert_eq!(
        not_ready_reason(resolved(waiter).await),
        "startup failed: bad listen address"
    );
    assert_eq!(
        not_ready_reason(node.wait_ready().await),
        "startup failed: bad listen address",
        "a later caller gets the same answer"
    );
}

#[tokio::test(start_paused = true)]
async fn dropping_the_start_guard_releases_waiters_so_a_cancelled_or_panicked_start_never_hangs() {
    let node = bare_node();
    let waiter = spawn_waiter(&node);

    drop(node.startup_guard());

    let reason = not_ready_reason(resolved(waiter).await);
    assert!(reason.contains("start() ended"), "{reason}");
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_that_begins_before_the_node_is_ready_releases_waiters_with_an_error() {
    let node = bare_node();
    let waiter = spawn_waiter(&node);

    node.shutdown(Duration::from_secs(30))
        .await
        .expect("a bare node shuts down");

    let reason = not_ready_reason(resolved(waiter).await);
    assert!(reason.contains("shutdown"), "{reason}");
    assert!(
        not_ready_reason(node.wait_ready().await).contains("shutdown"),
        "a caller after the shutdown is refused too"
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_became_ready_stays_ready_and_a_late_end_changes_nothing() {
    let node = bare_node();
    node.mark_ready();

    node.end_startup("too late");
    drop(node.startup_guard());
    node.shutdown(Duration::from_secs(30))
        .await
        .expect("a bare node shuts down");

    assert!(
        node.wait_ready().await.is_ok(),
        "readiness is a fact, a later shutdown does not undo it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_ended_cannot_become_ready_afterwards() {
    let node = bare_node();
    node.end_startup("startup failed: first");

    node.mark_ready();

    assert_eq!(
        not_ready_reason(node.wait_ready().await),
        "startup failed: first"
    );
}

#[tokio::test(start_paused = true)]
async fn start_after_a_shutdown_began_returns_without_serving_and_is_never_ready() {
    let node = bare_node();
    node.shutdown(Duration::from_secs(30))
        .await
        .expect("a bare node shuts down");

    let started = tokio::time::timeout(HANG_GUARD, node.clone().start())
        .await
        .expect("start must observe the shutdown instead of initializing");

    assert!(started.is_ok(), "{started:?}");
    assert!(node.shutdown_result().is_some_and(|result| result.is_ok()));
    assert!(matches!(
        node.wait_ready().await,
        Err(NodeError::NotReady(_))
    ));
}
