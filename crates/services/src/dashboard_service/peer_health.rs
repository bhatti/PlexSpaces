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

//! Which peer nodes the dashboard currently cannot reach: a circuit breaker per peer, and the
//! state its log lines follow (once when a peer starts to fail, once when it answers again).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use tonic::Code;

/// How long a failed peer is not called again. It is longer than the dashboard's refresh
/// period, so a refresh does not dial a peer that refused the previous one; after it, one call
/// goes through and its outcome closes or re-opens the breaker.
pub(super) const PEER_FAILURE_COOLDOWN: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct Failing {
    retry_at: Instant,
    /// The code the caller got for the failure, answered again while the breaker is open.
    code: Code,
}

/// The peers whose last dashboard call failed.
///
/// A refresh makes several calls per peer every few seconds; a peer that is not trusted or is
/// down would otherwise cost a dial and a WARN per call. The first failure of a peer opens its
/// breaker: calls to it fail at once with the same code, without dialing, until
/// [`PEER_FAILURE_COOLDOWN`] has passed, and only the failure that opened it is news (WARN).
#[derive(Debug, Default)]
pub(super) struct PeerHealth {
    failing: Mutex<HashMap<String, Failing>>,
}

impl PeerHealth {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Failing>> {
        self.failing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records a failed call to `node_id` that the caller saw as `code` and opens (or extends)
    /// the breaker; `true` when the peer was not failing before.
    pub(super) fn record_failure(&self, node_id: &str, code: Code) -> bool {
        self.lock()
            .insert(
                node_id.to_string(),
                Failing {
                    retry_at: Instant::now() + PEER_FAILURE_COOLDOWN,
                    code,
                },
            )
            .is_none()
    }

    /// Records a successful call to `node_id`; `true` when the peer was failing before.
    pub(super) fn record_success(&self, node_id: &str) -> bool {
        self.lock().remove(node_id).is_some()
    }

    /// The code to answer with, without calling the peer, while its breaker is open.
    pub(super) fn refused(&self, node_id: &str) -> Option<Code> {
        self.lock()
            .get(node_id)
            .filter(|failing| Instant::now() < failing.retry_at)
            .map(|failing| failing.code)
    }

    /// Forgets the peers that are not in `known` (a node that left the node table).
    pub(super) fn retain_known(&self, known: &HashSet<&str>) {
        self.lock()
            .retain(|node_id, _| known.contains(node_id.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_news_once_until_the_peer_answers() {
        let health = PeerHealth::default();
        assert!(
            health.record_failure("n1", Code::Internal),
            "the first failure"
        );
        assert!(!health.record_failure("n1", Code::Internal), "a repeat");
        assert!(
            health.record_failure("n2", Code::Internal),
            "another peer is its own state"
        );
        assert!(
            health.record_success("n1"),
            "the first success after a failure"
        );
        assert!(!health.record_success("n1"), "a repeat");
        assert!(
            health.record_failure("n1", Code::Internal),
            "failing again is news again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_breaker_answers_the_failure_code_until_the_cooldown_passes() {
        let health = PeerHealth::default();
        assert_eq!(health.refused("n1"), None);
        health.record_failure("n1", Code::Unavailable);
        assert_eq!(health.refused("n1"), Some(Code::Unavailable));
        assert_eq!(health.refused("n2"), None, "another peer is not refused");

        tokio::time::advance(PEER_FAILURE_COOLDOWN).await;
        assert_eq!(
            health.refused("n1"),
            None,
            "one call may probe the peer again"
        );

        health.record_failure("n1", Code::Unavailable);
        assert_eq!(
            health.refused("n1"),
            Some(Code::Unavailable),
            "a failed probe re-opens it"
        );
        health.record_success("n1");
        assert_eq!(health.refused("n1"), None);
    }

    #[test]
    fn a_peer_that_left_the_node_table_is_forgotten() {
        let health = PeerHealth::default();
        health.record_failure("gone", Code::Internal);
        health.record_failure("kept", Code::Internal);
        health.retain_known(&HashSet::from(["kept"]));
        assert!(
            health.record_failure("gone", Code::Internal),
            "forgotten, so news again"
        );
        assert!(!health.record_failure("kept", Code::Internal));
    }
}
