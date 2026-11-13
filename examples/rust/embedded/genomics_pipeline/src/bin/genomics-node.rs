// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Genomics Pipeline Node Binary
//!
//! Runs one node of the distributed genomics pipeline: the node itself is configured by a
//! release YAML (identity, address, seed nodes, security) and the pipeline application by a
//! small TOML file holding its worker-pool sizes.
//!
//! ## Usage
//!
//! ```bash
//! export PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem   # the same key on every node
//! APP_CONFIG_PATH=config/app-node2.toml \
//!     genomics-node --release-config config/node2.yaml
//! ```
//!
//! `scripts/multi_node_start.sh` starts all four nodes.
//!
//! ## Design decisions
//!
//! - The node id and listen address come from the release YAML only: one source of truth, no
//!   command-line overrides that could disagree with the seed-node lists of the other nodes.
//! - The pool sizes are read from `APP_CONFIG_PATH` (or `./release.toml`) with
//!   `ConfigBootstrap::load_from_release_toml`, and a missing or invalid file is an error.
//!   `ConfigBootstrap::load` is not used because it tries the environment first and, as read
//!   from its code, every field of [`GenomicsPipelineConfig`] has a default, so that attempt can
//!   succeed without ever reading the file and give every node the same default pools (not
//!   run to confirm; tracked in PROJECT_TRACKER.md). Here a wrong file is an error.
//! - A stop signal (SIGTERM or SIGINT) is registered before the node is built, so one sent while
//!   the node is starting is not lost, and it runs the node's single-flight `Node::shutdown`.

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};

use genomics_pipeline::{config::GenomicsPipelineConfig, GenomicsPipelineApplication};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_application::ApplicationNode;
use plexspaces_node::{ConfigBootstrap, ConfigLoader, NodeBuilder};

/// Command line arguments
#[derive(Parser, Debug)]
#[command(name = "genomics-node")]
#[command(about = "PlexSpaces Genomics Pipeline Node", long_about = None)]
struct Args {
    /// Release YAML of this node (identity, address, seed nodes, security)
    #[arg(long)]
    release_config: String,
}

/// SIGTERM and SIGINT, registered when created.
struct StopSignals {
    sigint: tokio::signal::unix::Signal,
    sigterm: tokio::signal::unix::Signal,
}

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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args = Args::parse();
    let mut stop_signals = StopSignals::install().context("Cannot listen for SIGTERM/SIGINT")?;

    let mut spec = ConfigLoader::new()
        .load_release_spec(&args.release_config)
        .await
        .with_context(|| format!("Failed to load release config '{}'", args.release_config))?;
    let node_config = spec
        .node
        .clone()
        .with_context(|| format!("'{}' has no node section", args.release_config))?;
    anyhow::ensure!(!node_config.id.is_empty(), "node.id is empty in '{}'", args.release_config);
    plexspaces_common::config_manager::initialize_with_node_id(&mut spec, &node_config.id);

    let app_config: GenomicsPipelineConfig = ConfigBootstrap::load_from_release_toml()
        .context("Failed to load the application config (set APP_CONFIG_PATH to the app TOML)")?;
    info!(
        node_id = %node_config.id,
        listen_addr = %node_config.listen_addr,
        qc = app_config.worker_pools.qc,
        alignment = app_config.worker_pools.alignment,
        chromosome = app_config.worker_pools.chromosome,
        annotation = app_config.worker_pools.annotation,
        report = app_config.worker_pools.report,
        "Starting genomics pipeline node"
    );

    let node = Arc::new(
        NodeBuilder::new(node_config.id.clone())
            .with_listen_addr(node_config.listen_addr.clone())
            .with_release_spec(spec)
            .build()
            .await,
    );
    let shutdown_bound = node.configured_shutdown_timeout().await;

    // Applications are named per tenant; every operation on this one uses this scope.
    let ctx = RequestContext::new_without_auth("genomics".to_string(), "genomics-pipeline".to_string());
    let manager = node.application_manager();
    manager
        .register(&ctx, Box::new(GenomicsPipelineApplication::with_config(app_config)))
        .await
        .context("Failed to register genomics application")?;
    manager.set_node_context(node.clone() as Arc<dyn ApplicationNode>).await;
    manager
        .start(&ctx, "genomics-pipeline")
        .await
        .context("Failed to start genomics application")?;

    let mut node_task = tokio::spawn({
        let node = node.clone();
        async move { node.start().await }
    });

    let ready = async {
        match node.wait_ready().await {
            Ok(()) => info!(listen_addr = %node_config.listen_addr, "Node is ready"),
            Err(error) => warn!(%error, "Node did not become ready"),
        }
    };
    tokio::pin!(ready);

    // Ends when the node task ends (its own failure or a shutdown) or a stop signal arrives;
    // `ready` only logs, so it never decides the outcome.
    let mut ready_logged = false;
    let ended = loop {
        tokio::select! {
            () = &mut ready, if !ready_logged => ready_logged = true,
            ended = &mut node_task => break Some(ended),
            signal = stop_signals.recv() => {
                info!(signal, bound = ?shutdown_bound, "Stop signal received; shutting the node down");
                break None;
            }
        }
    };

    let ended = match ended {
        Some(ended) => ended,
        None => {
            // Single-flight: joins a shutdown the node's own handlers already started.
            node.shutdown(shutdown_bound)
                .await
                .context("Node shutdown did not complete cleanly")?;
            // The node's own sequence ends within `shutdown_bound`; a serve task that outlives
            // it by more than this margin is hung, and the process must not wait forever.
            tokio::time::timeout(shutdown_bound + std::time::Duration::from_secs(2), node_task)
                .await
                .context("Node task did not end after the shutdown")?
        }
    };
    ended
        .context("Node task panicked")?
        .context("Node stopped with an error")?;
    // The node ended: that is only a clean exit if a complete shutdown preceded it.
    match node.shutdown_result() {
        Some(Ok(())) => {}
        Some(Err(error)) => anyhow::bail!("Node shutdown failed: {error}"),
        None => anyhow::bail!("Node stopped without a shutdown"),
    }
    info!("Node shutdown complete");
    Ok(())
}
