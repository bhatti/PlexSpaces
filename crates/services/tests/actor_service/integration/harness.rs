// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Test Harness for Multi-Process Integration Testing
//!
//! Manages lifecycle of multiple ActorService nodes running in separate processes.

use plexspaces_proto::ActorServiceClient;
use std::path::PathBuf;
use tokio::process::{Child, Command};
use tonic::transport::Channel;

/// The `node_runner` binary Cargo built for this test run.
///
/// Design decision: the path comes from `CARGO_BIN_EXE_node_runner`, set at compile time, so
/// Cargo builds the binary before the test and the harness can never run a stale one found by a
/// directory search. The test target requires the `test-support` feature (see Cargo.toml), which
/// `node_runner` needs; there is no runtime fallback and nothing to skip.
fn node_runner_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_node_runner"))
}

/// Test harness that manages multiple node processes
pub struct TestHarness {
    nodes: Vec<NodeProcess>,
    disable_auth: bool,
}

/// A single node process with its gRPC client
pub struct NodeProcess {
    pub node_id: String,
    pub port: u16,
    pub process: ChildGuard,
    pub client: ActorServiceClient<Channel>,
}

impl TestHarness {
    /// Create a new test harness. Each node gets a port reserved from the operating system.
    pub fn new() -> Self {
        TestHarness {
            nodes: vec![],
            disable_auth: false,
        }
    }

    /// Create a test harness with authentication disabled for testing.
    pub fn new_with_auth_disabled() -> Self {
        TestHarness {
            nodes: vec![],
            disable_auth: true,
        }
    }

    /// Spawn a new node process
    ///
    /// # Arguments
    /// * `node_id` - Unique identifier for this node
    ///
    /// # Returns
    /// Reference to the spawned node process
    pub async fn spawn_node(
        &mut self,
        node_id: &str,
    ) -> Result<&NodeProcess, Box<dyn std::error::Error>> {
        let port = plexspaces_test_utils::net::reserve_free_port();

        println!("Spawning node {} on port {}...", node_id, port);

        let binary_path = node_runner_binary();

        println!("Using node_runner at: {}", binary_path.display());

        // Spawn node_runner binary
        let mut cmd = Command::new(&binary_path);
        cmd.arg(node_id).arg(port.to_string());
        // A panicking test or a dropped future still ends the child (see `ChildGuard`).
        cmd.kill_on_drop(true);
        if self.disable_auth {
            cmd.env("PLEXSPACES_DISABLE_AUTH", "1");
        }
        let mut process = ChildGuard(
            cmd.spawn()
                .map_err(|e| format!("Failed to spawn node_runner: {}", e))?,
        );

        let addr = format!("http://127.0.0.1:{}", port);
        // The guard kills the child on every early return and when this future is dropped.
        let listening = plexspaces_test_utils::net::wait_until_listening(
            ("127.0.0.1", port),
            plexspaces_test_utils::wait::HANG_GUARD,
        );
        tokio::select! {
            listening = listening => {
                if !listening {
                    return Err(format!("Node {node_id} never listened on {addr}").into());
                }
            }
            exit = process.exited() => {
                return Err(format!("Node {node_id} exited before it listened on {addr}: {exit:?}").into());
            }
        }
        let client = ActorServiceClient::connect(addr.clone())
            .await
            .map_err(|e| format!("Failed to connect to node {node_id} at {addr}: {e}"))?;

        println!("Node {} ready at {}", node_id, addr);

        let node = NodeProcess {
            node_id: node_id.to_string(),
            port,
            process,
            client,
        };

        self.nodes.push(node);
        Ok(self.nodes.last().unwrap())
    }

    /// Get a mutable reference to a node by ID
    pub fn get_node(&mut self, node_id: &str) -> Option<&mut NodeProcess> {
        self.nodes.iter_mut().find(|n| n.node_id == node_id)
    }

    /// Get all nodes
    pub fn nodes(&mut self) -> &mut [NodeProcess] {
        &mut self.nodes
    }

    /// Shutdown all nodes gracefully
    pub async fn shutdown(&mut self) {
        println!("Shutting down {} nodes...", self.nodes.len());
        for node in &mut self.nodes {
            println!(
                "Killing node {} (pid: {:?})...",
                node.node_id,
                node.process.id()
            );
            node.process.kill().await;
        }
        self.nodes.clear();
        println!("All nodes shut down");
    }
}

/// A `node_runner` child. It is spawned with `kill_on_drop`, so a panicking test, a cancelled
/// spawn or an early return signals the child and tokio reaps it in the background; `kill` ends
/// and reaps it synchronously for the tests that must observe the exit.
pub struct ChildGuard(Child);

impl ChildGuard {
    /// The operating system process id, `None` once the child has been reaped.
    pub fn id(&self) -> Option<u32> {
        self.0.id()
    }

    /// Resolves with the exit status once the child has exited.
    async fn exited(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.wait().await
    }

    /// Kills the child and waits until it is reaped.
    pub async fn kill(&mut self) {
        let _ = self.0.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_child_that_exits_is_reported_with_its_status() {
        let mut child = ChildGuard(Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap());

        let status = child.exited().await.unwrap();

        assert_eq!(status.code(), Some(3));
    }

    #[tokio::test]
    async fn killing_the_guard_ends_a_running_child_and_reaps_it() {
        let mut child = ChildGuard(
            Command::new("sleep")
                .arg("600")
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
        let pid = child.id().unwrap();

        child.kill().await;

        // A reaped child leaves no process behind, so signal 0 finds nothing.
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .unwrap()
            .status
            .success();
        assert!(!alive);
    }

    #[tokio::test]
    async fn test_harness_spawn_and_shutdown() {
        let mut harness = TestHarness::new();

        // Spawn two nodes
        let node1 = harness.spawn_node("test_node1").await;
        assert!(node1.is_ok());

        let node2 = harness.spawn_node("test_node2").await;
        assert!(node2.is_ok());

        // Verify nodes are running
        assert_eq!(harness.nodes().len(), 2);
        assert_eq!(harness.nodes()[0].node_id, "test_node1");
        assert_eq!(harness.nodes()[1].node_id, "test_node2");

        // Shutdown
        harness.shutdown().await;
        assert_eq!(harness.nodes().len(), 0);
    }
}
