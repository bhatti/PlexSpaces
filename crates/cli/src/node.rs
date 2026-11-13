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

//! Node status, health, and lifecycle commands

use anyhow::{Context, Result};
use clap::Subcommand;
use plexspaces_node::NodeBuilder;
use plexspaces_proto::node::v1::{
    node_service_client::NodeServiceClient, ConnectNodesRequest, DisconnectNodesRequest,
    ListConnectedNodesRequest,
};
use plexspaces_proto::prost_types;
use plexspaces_proto::system::v1::{system_service_client::SystemServiceClient, GetHealthRequest};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tonic::Request;
use tracing::{debug, info};
use ulid::Ulid;

pub async fn status(node_addr: &str) -> Result<()> {
    let channel = crate::node_channel::connect(node_addr).await?;

    let mut client = SystemServiceClient::new(channel);

    println!("📊 Node Status: {}", node_addr);

    let request = GetHealthRequest {
        request_id: Ulid::new().to_string(),
        components: vec![],
    };
    let response = client
        .get_health(tonic::Request::new(request))
        .await
        .context("Failed to get node status")?
        .into_inner();

    println!("   Overall Status: {:?}", response.overall_status);
    println!("   Health Checks: {}", response.checks.len());

    Ok(())
}

/// Start a PlexSpaces node instance
pub async fn start(node_id: &str, listen_addr: &str, release_config: Option<&str>) -> Result<()> {
    init_tracing();
    info!("╔════════════════════════════════════════════════════════════════╗");
    info!("║     Starting PlexSpaces Node                                  ║");
    info!("╚════════════════════════════════════════════════════════════════╝");
    info!("WASM: SimpleActor reinstantiation deadlock fix active (get_state before drop, no mid-path lock)");
    info!(node_id = %node_id, listen_addr = %listen_addr, "Node starting");

    // Create shutdown channel for fatal errors FIRST (before any initialization)
    // This allows fatal errors during node construction to signal the main thread to exit
    // CRITICAL: Must be registered BEFORE NodeBuilder::build() which calls initialize_services()
    let (fatal_error_tx, mut fatal_error_rx) = tokio::sync::oneshot::channel::<String>();
    use plexspaces_services::service_locator::register_fatal_error_channel;
    register_fatal_error_channel(fatal_error_tx);

    let spec = release_spec(node_id, listen_addr, release_config).await;
    let builder = NodeBuilder::new(node_id.to_string())
        .with_listen_addr(listen_addr.to_string())
        .with_release_spec(spec);

    // Registered before the node starts and independent of the node's own handlers, so a signal
    // sent while the node is still starting is not lost to the default action (which would end
    // the process without a shutdown).
    let mut stop_signals = StopSignals::install().context("Cannot listen for SIGTERM/SIGINT")?;

    // Create node using NodeBuilder (this may call fatal_exit() if security validation fails)
    // Note: build() returns Node directly, not Result - fatal errors are handled via fatal_exit()
    let node = Arc::new(builder.build().await);
    // The bounds come from the node, which normalizes the release config the same way for its
    // shutdown, so the process never gives up on the node earlier than the node does.
    let shutdown_bound = node.configured_shutdown_timeout().await;
    let exit_bound = shutdown_bound + EXIT_MARGIN;

    // Start node in spawned task
    let node_task = tokio::spawn({
        let node = node.clone();
        async move { node.start().await }
    });

    // Resolves when the node serves; an error means it will not (supervise_node reports why).
    let announce_ready = async {
        match node.wait_ready().await {
            Ok(()) => {
                info!("✅ Node started successfully!");
                info!("   Listening on: {}", listen_addr);
                info!("   gRPC endpoint: http://{}", listen_addr);
            }
            Err(error) => debug!(%error, "Node did not become ready"),
        }
    };
    let stop_signal = async {
        let signal = stop_signals.recv().await;
        info!(signal, bound = ?exit_bound, "Stop signal received; shutting the node down");
    };
    // Single-flight: joins the shutdown the node's own handlers started, or starts it when the
    // signal came before they existed.
    let shut_down = || async {
        let _ = node.shutdown(shutdown_bound).await;
    };
    // Wait for the node to end OR a fatal error from anywhere
    // This follows the Go graceful shutdown pattern where the main thread listens
    // for both OS signals and internal fatal error signals
    let exit = tokio::select! {
        exit = supervise_node(
            node_task,
            announce_ready,
            stop_signal,
            shut_down,
            || node.shutdown_result(),
            exit_bound,
        ) => exit,
        fatal_error = &mut fatal_error_rx => exit_on_fatal_error(fatal_error),
    };
    finish(exit)
}

/// Tracing to stderr (which the test scripts capture); `RUST_LOG` selects the level, `warn` by
/// default.
fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
}

/// A fatal error from anywhere in the process ends it at once with exit code 1.
fn exit_on_fatal_error(fatal_error: Result<String, tokio::sync::oneshot::error::RecvError>) -> ! {
    match fatal_error {
        Ok(msg) => {
            tracing::error!("Fatal error during startup: {}", msg);
            eprintln!("FATAL: {}", msg);
        }
        Err(_) => {
            // Channel closed - fatal_exit was called (sender dropped)
            // This happens when fatal_exit() calls _exit() after sending
            tracing::error!("Fatal error channel closed - fatal_exit() was called");
            eprintln!("FATAL: Process terminated due to fatal initialization error");
        }
    }
    std::process::exit(1);
}

/// Turns how the node ended into the process result: `Ok` for a clean shutdown, exit code 1
/// otherwise.
fn finish(exit: NodeExit) -> Result<()> {
    match exit {
        NodeExit::Clean => {
            info!("Node shut down");
            Ok(())
        }
        NodeExit::Forced(reason) => {
            tracing::error!(reason = %reason, "Node did not shut down cleanly");
            eprintln!("FATAL: {reason}");
            std::process::exit(1);
        }
    }
}

/// The release spec the node runs with: the file at `release_config` (a failure to load it is
/// fatal) or the defaults, with the CLI's node id applied.
async fn release_spec(
    node_id: &str,
    listen_addr: &str,
    release_config: Option<&str>,
) -> plexspaces_proto::node::v1::ReleaseSpec {
    let mut spec = if let Some(release_config_path) = release_config {
        load_release_spec_file(release_config_path, node_id, listen_addr).await
    } else {
        // No release config provided - use defaults
        use plexspaces_common::release_config::create_default_release_config;
        create_default_release_config(
            "plexspaces-cluster".to_string(),
            "1.0.0".to_string(),
            node_id.to_string(),
            listen_addr.to_string(),
        )
    };

    // The CLI id is passed explicitly: the environment stays an operator input and is never
    // written back by the process.
    plexspaces_common::config_manager::initialize_with_node_id(&mut spec, node_id);
    spec
}

/// Loads the release spec at `release_config_path`; a failure ends the process, because the file
/// was asked for explicitly.
async fn load_release_spec_file(
    release_config_path: &str,
    node_id: &str,
    listen_addr: &str,
) -> plexspaces_proto::node::v1::ReleaseSpec {
    if tracing::enabled!(tracing::Level::DEBUG) {
        debug!("Loading release config from: {}", release_config_path);
    }
    use plexspaces_node::config::loader::ConfigLoader;
    let loader = ConfigLoader::new();
    match loader.load_release_spec(release_config_path).await {
        Ok(mut spec) => {
            // CRITICAL: Override node.id from CLI args (CLI args take precedence over release config)
            // This ensures actor IDs use the correct node ID (e.g., node1, node2, node3) instead of
            // the hardcoded value in release.yaml (e.g., my-node)
            if let Some(ref mut node_config) = spec.node {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        "Overriding node.id from '{}' to '{}' (from CLI --node-id)",
                        node_config.id, node_id
                    );
                }
                node_config.id = node_id.to_string();
            } else {
                // Create node config if missing
                spec.node = Some(plexspaces_proto::node::v1::NodeConfig {
                    id: node_id.to_string(),
                    listen_addr: listen_addr.to_string(),
                    ..Default::default()
                });
            }
            spec
        }
        Err(e) => {
            // FATAL: If release config path was explicitly provided, fail startup
            eprintln!(
                "FATAL: Failed to load release config from '{}': {}",
                release_config_path, e
            );
            eprintln!("       Release config loading is mandatory when --release-config is specified.");
            eprintln!(
                "       Fix the configuration file or remove --release-config to use defaults."
            );
            std::process::exit(1);
        }
    }
}

/// Time the process waits for the node, on top of the node's global shutdown bound, once a stop
/// signal arrived: the node's own sequence ends at that bound, and this covers what runs after
/// it (closing the server).
const EXIT_MARGIN: Duration = Duration::from_secs(2);

/// How the node ended, which is how the process exits.
#[derive(Debug, PartialEq, Eq)]
enum NodeExit {
    /// The node shut down and reported success: exit code 0.
    Clean,
    /// The node failed, shut down with an error, or did not finish in time: exit code 1.
    Forced(String),
}

/// Awaits the node task and decides how the process ends.
///
/// Design decision: on a stop signal the process itself calls `shut_down`, the node's
/// single-flight `Node::shutdown`, and then waits for the node task. If the node's own SIGTERM and
/// SIGINT handlers already started the sequence, the call joins it and runs nothing; if the
/// signal came before those handlers existed (the node is still starting), the call is what stops
/// the node, so the process shuts down cleanly and exits 0 when the node reports success instead
/// of waiting out `bound` and exiting 1. Everything from the signal on, the shutdown and the end
/// of the node task, has `bound` in total, and the process exits with the node's result instead
/// of returning at once and cutting the shutdown short. Rejected alternatives: acting on the
/// signal only to start a clock (a signal during startup then never stopped the node, and the
/// process ended `Forced` after `bound`), gating signals on the node being ready (a signal
/// would be ignored or queued meanwhile), and waiting for the node without a bound (a hung teardown would hold the
/// process until it is killed).
///
/// Design decision: readiness is `Node::wait_ready`, a signal the node itself sets when its
/// listeners are bound and serving, and `announce_ready` (which awaits it) runs next to the node
/// task and the stop signal; it never gates them. The "started" log line is printed when the
/// node is ready, and a node that fails to start, or a stop signal, is handled at once whether or
/// not the node was ready. Rejected alternative: the fixed 200 ms pause after spawning the node
/// (a guess: it printed "started" for a node that failed or was still starting).
///
/// A stop signal during startup: the node observes the shutdown it requested and cancels its
/// startup (`Node::start` returns without serving once the shutdown is over), so the exit is
/// clean instead of the node initializing until it serves. Only the step running at that moment
/// finishes first (`Node::start` documents the narrow window).
async fn supervise_node<Shutdown: Future<Output = ()>>(
    mut node_task: tokio::task::JoinHandle<Result<(), plexspaces_node::NodeError>>,
    announce_ready: impl Future<Output = ()>,
    stop_signal: impl Future<Output = ()>,
    shut_down: impl FnOnce() -> Shutdown,
    shutdown_result: impl FnOnce() -> Option<Result<(), String>>,
    bound: Duration,
) -> NodeExit {
    tokio::pin!(announce_ready, stop_signal);
    let mut announced = false;
    let joined = loop {
        tokio::select! {
            joined = &mut node_task => break joined,
            () = &mut announce_ready, if !announced => announced = true,
            () = &mut stop_signal => {
                match stop_node(&mut node_task, shut_down, bound).await {
                    Ok(joined) => break joined,
                    Err(forced) => return forced,
                }
            }
        }
    };
    match joined {
        Err(join_error) => NodeExit::Forced(format!("Node task failed: {join_error}")),
        Ok(Err(error)) => NodeExit::Forced(format!("Node failed to start: {error}")),
        Ok(Ok(())) => match shutdown_result() {
            Some(Ok(())) => NodeExit::Clean,
            Some(Err(error)) => NodeExit::Forced(format!("Node shutdown failed: {error}")),
            None => NodeExit::Forced("Node stopped without a shutdown".to_string()),
        },
    }
}

/// Shuts the node down (single-flight) and waits for its task, all within `bound`. `Err` is the
/// exit when the bound passed: the task is aborted and the process gives up on the node.
async fn stop_node<Shutdown: Future<Output = ()>>(
    node_task: &mut tokio::task::JoinHandle<Result<(), plexspaces_node::NodeError>>,
    shut_down: impl FnOnce() -> Shutdown,
    bound: Duration,
) -> Result<Result<Result<(), plexspaces_node::NodeError>, tokio::task::JoinError>, NodeExit> {
    let stopping = async {
        shut_down().await;
        (&mut *node_task).await
    };
    match tokio::time::timeout(bound, stopping).await {
        Ok(joined) => Ok(joined),
        Err(_) => {
            node_task.abort();
            Err(NodeExit::Forced(format!("Node did not shut down within {bound:?}")))
        }
    }
}

/// SIGTERM and SIGINT (Ctrl+C elsewhere), registered when created so that no signal sent after
/// `install` is lost to the default action, which would end the process.
#[cfg(unix)]
struct StopSignals {
    sigint: tokio::signal::unix::Signal,
    sigterm: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            sigint: signal(SignalKind::interrupt())?,
            sigterm: signal(SignalKind::terminate())?,
        })
    }

    /// Completes with the name of the first signal received.
    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.sigint.recv() => "SIGINT",
            _ = self.sigterm.recv() => "SIGTERM",
        }
    }
}

/// Windows has Ctrl+C only.
#[cfg(not(unix))]
struct StopSignals;

#[cfg(not(unix))]
impl StopSignals {
    fn install() -> std::io::Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_node::NodeError;

    const BOUND: Duration = Duration::from_secs(32);

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// A node task that ends with `result` after `after`.
    fn node_ending(
        after: Duration,
        result: Result<(), NodeError>,
    ) -> tokio::task::JoinHandle<Result<(), NodeError>> {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            result
        })
    }

    /// Supervises `task` with a stop signal that arrives after `signal_after` (never for `None`)
    /// and returns the exit and the time it took.
    async fn supervised(
        task: tokio::task::JoinHandle<Result<(), NodeError>>,
        signal_after: Option<Duration>,
        shutdown_result: Option<Result<(), String>>,
    ) -> (NodeExit, Duration) {
        let started = tokio::time::Instant::now();
        let stop_signal = async move {
            match signal_after {
                Some(after) => tokio::time::sleep(after).await,
                None => std::future::pending().await,
            }
        };
        let exit = supervise_node(
            task,
            std::future::pending(),
            stop_signal,
            || async {},
            || shutdown_result,
            BOUND,
        )
        .await;
        (exit, started.elapsed())
    }

    /// A node that is still starting: it has no handlers of its own, so it ends only when the
    /// process shuts it down. Returns the task and the `Notify` that `shut_down` signals.
    fn node_stopped_only_by_shutdown() -> (tokio::task::JoinHandle<Result<(), NodeError>>, Arc<tokio::sync::Notify>) {
        let shutdown_called = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn({
            let shutdown_called = shutdown_called.clone();
            async move {
                shutdown_called.notified().await;
                Ok(())
            }
        });
        (task, shutdown_called)
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_signal_before_the_node_is_ready_shuts_it_down_and_exits_clean() {
        let (task, shutdown_called) = node_stopped_only_by_shutdown();
        let started = tokio::time::Instant::now();

        let exit = supervise_node(
            task,
            std::future::pending(),
            async { tokio::time::sleep(secs(1)).await },
            || async move { shutdown_called.notify_one() },
            || Some(Ok(())),
            BOUND,
        )
        .await;

        assert_eq!(exit, NodeExit::Clean);
        assert_eq!(started.elapsed(), secs(1), "the process did not wait out the bound");
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_that_never_returns_is_given_up_on_after_the_bound_from_the_signal() {
        let (task, _shutdown_called) = node_stopped_only_by_shutdown();
        let started = tokio::time::Instant::now();

        let exit = supervise_node(
            task,
            std::future::pending(),
            async {},
            || std::future::pending::<()>(),
            || None,
            BOUND,
        )
        .await;

        assert_eq!(started.elapsed(), BOUND);
        assert!(matches!(&exit, NodeExit::Forced(reason) if reason.contains("did not shut down within")), "{exit:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_signal_does_not_end_the_process_before_the_node_finished_its_shutdown() {
        let task = node_ending(secs(12), Ok(()));

        let (exit, elapsed) = supervised(task, Some(secs(1)), Some(Ok(()))).await;

        assert_eq!(exit, NodeExit::Clean);
        assert_eq!(elapsed, secs(12), "the process waited for the node, not for the signal");
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_ends_by_itself_cleanly_is_a_clean_exit() {
        let (exit, elapsed) =
            supervised(node_ending(secs(3), Ok(())), None, Some(Ok(()))).await;

        assert_eq!((exit, elapsed), (NodeExit::Clean, secs(3)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_never_ends_is_given_up_on_after_the_bound_from_the_signal() {
        let task = node_ending(Duration::from_secs(3600), Ok(()));

        let (exit, elapsed) = supervised(task, Some(secs(5)), None).await;

        assert_eq!(elapsed, secs(5) + BOUND);
        match exit {
            NodeExit::Forced(reason) => assert!(reason.contains("did not shut down within"), "{reason}"),
            NodeExit::Clean => panic!("a hung node is not a clean exit"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_that_failed_or_was_forced_is_a_forced_exit_with_its_reason() {
        let task = node_ending(secs(2), Ok(()));

        let (exit, _) = supervised(task, Some(secs(1)), Some(Err("hung: not stopped".to_string()))).await;

        assert_eq!(exit, NodeExit::Forced("Node shutdown failed: hung: not stopped".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_stopped_without_any_shutdown_is_a_forced_exit() {
        let (exit, _) = supervised(node_ending(secs(1), Ok(())), None, None).await;

        assert_eq!(exit, NodeExit::Forced("Node stopped without a shutdown".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_error_or_panic_is_a_forced_exit() {
        let failing = node_ending(secs(1), Err(NodeError::ConfigError("bad".to_string())));
        let (exit, _) = supervised(failing, None, None).await;
        assert!(matches!(&exit, NodeExit::Forced(reason) if reason.starts_with("Node failed to start: ")), "{exit:?}");

        let panicking: tokio::task::JoinHandle<Result<(), NodeError>> =
            tokio::spawn(async { panic!("boom") });
        let (exit, _) = supervised(panicking, None, None).await;
        assert!(matches!(&exit, NodeExit::Forced(reason) if reason.starts_with("Node task failed")), "{exit:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_ready_announcement_runs_beside_the_node_and_does_not_end_supervision() {
        let announced = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let announce = {
            let announced = announced.clone();
            async move {
                tokio::time::sleep(secs(1)).await;
                announced.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        };
        let started = tokio::time::Instant::now();

        let exit = supervise_node(
            node_ending(secs(3), Ok(())),
            announce,
            std::future::pending(),
            || async {},
            || Some(Ok(())),
            BOUND,
        )
        .await;

        assert_eq!(exit, NodeExit::Clean);
        assert!(announced.load(std::sync::atomic::Ordering::SeqCst), "announced when the node was ready");
        assert_eq!(started.elapsed(), secs(3), "supervision went on until the node ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_fails_before_it_is_ready_ends_supervision_without_an_announcement() {
        let announced = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let announce = {
            let announced = announced.clone();
            async move {
                std::future::pending::<()>().await;
                announced.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        };
        let failing = node_ending(secs(1), Err(NodeError::ConfigError("bad".to_string())));

        let exit = supervise_node(failing, announce, std::future::pending(), || async {}, || None, BOUND).await;

        assert!(matches!(&exit, NodeExit::Forced(reason) if reason.starts_with("Node failed to start: ")), "{exit:?}");
        assert!(!announced.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_signal_after_the_node_is_ready_calls_the_single_flight_shutdown_once() {
        let (task, shutdown_called) = node_stopped_only_by_shutdown();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shut_down = {
            let calls = calls.clone();
            move || async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                shutdown_called.notify_one();
            }
        };

        let exit = supervise_node(
            task,
            async { tokio::time::sleep(secs(1)).await },
            async { tokio::time::sleep(secs(2)).await },
            shut_down,
            || Some(Ok(())),
            BOUND,
        )
        .await;

        assert_eq!(exit, NodeExit::Clean);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

/// Real signals, sent to this process with `kill`, so the tests run one at a time.
#[cfg(all(test, unix))]
mod signal_tests {
    use super::*;

    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    const HANG_GUARD: Duration = Duration::from_secs(30);

    /// Sends `signal` (for example `INT`) to this process.
    fn send_to_self(signal: &str) {
        let status = std::process::Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(std::process::id().to_string())
            .status()
            .expect("kill runs");
        assert!(status.success());
    }

    #[tokio::test]
    async fn sigterm_and_sigint_both_start_the_exit_clock() {
        let _serial = ONE_AT_A_TIME.lock().await;
        for (signal, name) in [("TERM", "SIGTERM"), ("INT", "SIGINT")] {
            let mut stop_signals = StopSignals::install().expect("signal handlers");

            send_to_self(signal);

            let received = tokio::time::timeout(HANG_GUARD, stop_signals.recv()).await.unwrap();
            assert_eq!(received, name);
        }
    }

    /// The node installs its own handlers; the process-level listener must not take the signal
    /// from them.
    #[tokio::test]
    async fn the_node_handler_still_sees_the_signal_the_process_listener_saw() {
        let _serial = ONE_AT_A_TIME.lock().await;
        let mut stop_signals = StopSignals::install().expect("signal handlers");
        let mut node_handler =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();

        send_to_self("TERM");

        tokio::time::timeout(HANG_GUARD, node_handler.recv()).await.unwrap().unwrap();
        assert_eq!(tokio::time::timeout(HANG_GUARD, stop_signals.recv()).await.unwrap(), "SIGTERM");
    }
}

/// Subcommands for node connectivity (connect, disconnect, list).
#[derive(Subcommand)]
pub enum NodeCommands {
    /// Connect to remote nodes by address (same-cluster only).
    Connect {
        /// Node address to run the command against (e.g., localhost:8000)
        #[arg(long, default_value = "localhost:8000")]
        node: String,
        /// Remote node addresses to connect to (e.g., node2:8000, 192.168.1.10:8000)
        #[arg(long, short = 'a', value_delimiter = ',')]
        addresses: Vec<String>,
        /// Optional cluster name for grouping
        #[arg(long, default_value = "")]
        cluster: String,
        /// Timeout in seconds for each connection attempt (default: 5)
        #[arg(long, default_value = "5")]
        timeout_secs: u64,
    },
    /// Disconnect from nodes by node ID.
    Disconnect {
        /// Node address to run the command against
        #[arg(long, default_value = "localhost:8000")]
        node: String,
        /// Node IDs to disconnect (use `node list` to see IDs)
        #[arg(long, short = 'i', value_delimiter = ',')]
        node_ids: Vec<String>,
        /// Notify remote node before disconnecting
        #[arg(long)]
        notify_remote: bool,
    },
    /// List connected nodes.
    List {
        /// Node address to run the command against
        #[arg(long, default_value = "localhost:8000")]
        node: String,
        /// Filter by cluster name
        #[arg(long, default_value = "")]
        cluster: String,
        /// Include health status
        #[arg(long)]
        include_health: bool,
    },
}

/// Dispatches node connectivity subcommands.
pub async fn handle_node_command(cmd: NodeCommands) -> Result<()> {
    match cmd {
        NodeCommands::Connect {
            node,
            addresses,
            cluster,
            timeout_secs,
        } => connect_nodes(&node, &addresses, &cluster, timeout_secs).await,
        NodeCommands::Disconnect {
            node,
            node_ids,
            notify_remote,
        } => disconnect_nodes(&node, &node_ids, notify_remote).await,
        NodeCommands::List {
            node,
            cluster,
            include_health,
        } => list_connected_nodes(&node, &cluster, include_health).await,
    }
}

/// Lists connected nodes via NodeService ListConnectedNodes.
pub async fn list_connected_nodes(
    node_addr: &str,
    cluster: &str,
    include_health: bool,
) -> Result<()> {
    let channel = crate::node_channel::connect(node_addr).await?;

    let mut client = NodeServiceClient::new(channel);
    let req = Request::new(ListConnectedNodesRequest {
        request_id: Ulid::new().to_string(),
        cluster: cluster.to_string(),
        page_size: 100,
        page_token: String::new(),
        include_health,
    });
    let res = client
        .list_connected_nodes(req)
        .await
        .context("ListConnectedNodes failed")?;
    let inner = res.into_inner();

    println!("📋 Connected nodes ({} total):", inner.nodes.len());
    for n in &inner.nodes {
        let cluster_info = n
            .capabilities
            .get("cluster")
            .map(|c| format!(" cluster={}", c))
            .unwrap_or_default();
        println!("   {} @ {}{}", n.node_id, n.node_address, cluster_info);
    }
    Ok(())
}

/// Connects to remote nodes via NodeService ConnectNodes (same-cluster only).
pub async fn connect_nodes(
    node_addr: &str,
    addresses: &[String],
    cluster: &str,
    timeout_secs: u64,
) -> Result<()> {
    if addresses.is_empty() {
        anyhow::bail!("At least one address is required (--addresses)");
    }

    let channel = crate::node_channel::connect(node_addr).await?;

    let mut client = NodeServiceClient::new(channel);
    let req = Request::new(ConnectNodesRequest {
        request_id: Ulid::new().to_string(),
        node_addresses: addresses.to_vec(),
        cluster: cluster.to_string(),
        timeout: Some(prost_types::Duration {
            seconds: timeout_secs as i64,
            nanos: 0,
        }),
    });
    let res = client
        .connect_nodes(req)
        .await
        .context("ConnectNodes failed")?;
    let inner = res.into_inner();

    if !inner.connected.is_empty() {
        println!("✅ Connected: {:?}", inner.connected);
    }
    if !inner.failed.is_empty() {
        for (addr, err) in &inner.failed {
            eprintln!("❌ {}: {}", addr, err);
        }
    }
    if inner.connected.is_empty() && !inner.failed.is_empty() {
        anyhow::bail!("All connection attempts failed");
    }
    Ok(())
}

/// Disconnects from nodes via NodeService DisconnectNodes.
pub async fn disconnect_nodes(
    node_addr: &str,
    node_ids: &[String],
    notify_remote: bool,
) -> Result<()> {
    if node_ids.is_empty() {
        anyhow::bail!("At least one node ID is required (--node-ids)");
    }

    let channel = crate::node_channel::connect(node_addr).await?;

    let mut client = NodeServiceClient::new(channel);
    let req = Request::new(DisconnectNodesRequest {
        request_id: Ulid::new().to_string(),
        node_ids: node_ids.to_vec(),
        notify_remote,
    });
    let res = client
        .disconnect_nodes(req)
        .await
        .context("DisconnectNodes failed")?;
    let inner = res.into_inner();

    if !inner.disconnected.is_empty() {
        println!("✅ Disconnected: {:?}", inner.disconnected);
    }
    if !inner.failed.is_empty() {
        for (id, err) in &inner.failed {
            eprintln!("❌ {}: {}", id, err);
        }
    }
    Ok(())
}
