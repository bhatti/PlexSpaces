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

//! Backoff waits that end early on shutdown.

use std::time::Duration;
use tokio::sync::watch;

/// Sleeps `delay` unless `shutdown` turns true first, so a long backoff neither delays a stop
/// nor keeps its owner alive. Returns whether the full delay elapsed with no shutdown.
pub async fn sleep_unless_shut_down(shutdown: &watch::Sender<bool>, delay: Duration) -> bool {
    let mut stopped = shutdown.subscribe();
    tokio::select! {
        () = tokio::time::sleep(delay) => !*shutdown.borrow(),
        _ = stopped.wait_for(|down| *down) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_full_delay_elapses_without_a_shutdown() {
        let (tx, _rx) = watch::channel(false);
        assert!(sleep_unless_shut_down(&tx, Duration::from_secs(30)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_the_wait_ends_it_early() {
        let (tx, _rx) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let (elapsed, ()) = tokio::join!(
            sleep_unless_shut_down(&tx, Duration::from_secs(30)),
            async {
                tx.send_replace(true);
            }
        );
        assert!(!elapsed);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_that_already_happened_returns_at_once() {
        let (tx, _rx) = watch::channel(true);
        assert!(!sleep_unless_shut_down(&tx, Duration::from_secs(30)).await);
    }
}
