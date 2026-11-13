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

//! Ports and readiness of servers started by tests.

use std::time::Duration;

use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::time::Instant;

/// Pause between failed connection attempts.
const RETRY_PAUSE: Duration = Duration::from_millis(10);

/// Returns a loopback TCP port that was free a moment ago, for a server the test starts.
///
/// The operating system picks the port (bind to port 0) so that tests running in parallel, in
/// this process or another, never share a hard-coded number.
///
/// # Why the listener is dropped
/// The servers under test (a node, a gRPC endpoint) bind their own address from a configured
/// `host:port`, so the test cannot hand them an already bound socket. The port is therefore
/// released before it is returned, and another process could take it before the server binds:
/// the window is small and the kernel hands out ephemeral ports round-robin, so a collision is
/// rare. Rejected: a static counter of base ports, which collides with whatever else runs on the
/// machine and across test binaries; holding the listener, which would make the server's own
/// bind fail. If a flake from this window is ever seen, retry the server start with a new port
/// rather than adding sleeps.
///
/// # Panics
/// If the loopback interface cannot bind a socket, which no test can continue without.
///
/// # Examples
/// ```rust
/// let port = plexspaces_test_utils::net::reserve_free_port();
/// let addr = format!("127.0.0.1:{port}");
/// # assert!(port != 0 && addr.ends_with(&port.to_string()));
/// ```
pub fn reserve_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("the loopback interface must be able to bind a port");
    listener
        .local_addr()
        .expect("a bound listener has a local address")
        .port()
}

/// Waits until `addr` accepts TCP connections; returns false if it does not within `deadline`.
///
/// `deadline` is a hang guard, not an expectation: choose it generously (30s), a ready server
/// returns on the first attempt that succeeds.
///
/// # Why it polls
/// The node has no readiness notification yet, so a test that starts a node on another task
/// cannot await a signal that it serves. The only sleep is the pause after a refused connect,
/// inside the deadline. Replace this with an await on `Node::ready` once that exists; every test
/// that needs it goes through here, so that is the one place to change.
///
/// # Examples
/// ```rust,no_run
/// # async fn doc() {
/// use std::time::Duration;
/// assert!(plexspaces_test_utils::net::wait_until_listening("127.0.0.1:8080", Duration::from_secs(30)).await);
/// # }
/// ```
pub async fn wait_until_listening(addr: impl ToSocketAddrs, deadline: Duration) -> bool {
    let give_up = Instant::now() + deadline;
    loop {
        if TcpStream::connect(&addr).await.is_ok() {
            return true;
        }
        if Instant::now() >= give_up {
            return false;
        }
        tokio::time::sleep(RETRY_PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_port_is_nonzero_and_can_be_bound_at_once() {
        let port = reserve_free_port();

        assert_ne!(port, 0);
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))
            .expect("the reserved port was released");
        assert_eq!(listener.local_addr().unwrap().port(), port);
    }

    #[test]
    fn a_port_held_by_a_listener_is_not_handed_out_again() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held_port = held.local_addr().unwrap().port();

        for _ in 0..16 {
            assert_ne!(reserve_free_port(), held_port);
        }
    }

    #[tokio::test]
    async fn a_listening_address_is_ready_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        assert!(wait_until_listening(addr, Duration::from_secs(30)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_nobody_listens_on_is_reported_after_the_deadline() {
        let unused = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };

        assert!(!wait_until_listening(unused, Duration::from_secs(30)).await);
    }

    #[tokio::test]
    async fn a_server_that_starts_later_is_found() {
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reserved.local_addr().unwrap();
        drop(reserved);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
            started_tx.send(()).unwrap();
            // Keep accepting until the test ends.
            loop {
                let _ = listener.accept().await;
            }
        });

        assert!(wait_until_listening(addr, Duration::from_secs(30)).await);

        started_rx.await.unwrap();
        server.abort();
    }
}
