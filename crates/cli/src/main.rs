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

//! PlexSpaces CLI Tool
//!
//! Deploy and manage applications, run a node, manage Firecracker VMs, and generate certificates,
//! release configs and JWTs. Design choice: the commands mirror a function-as-a-service workflow
//! (`deploy`, `invoke`, `list`, `undeploy`) and deliberately expose no low-level WASM module
//! management.

use anyhow::Result;
use clap::{Parser, Subcommand};

mod actor;
mod application;
#[cfg(feature = "firecracker")]
mod firecracker;
mod node;
mod node_channel;
mod token;

use plexspaces_cli::security;

#[derive(Parser)]
#[command(name = "plexspaces")]
#[command(about = "PlexSpaces CLI - Manage actors and framework", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Deploy an application (like AWS Lambda deploy)
    Deploy {
        /// Node address (e.g., localhost:8000)
        #[arg(long, default_value = "localhost:8000")]
        node: String,

        /// Application ID
        #[arg(short = 'i', long)]
        app_id: String,

        /// Application version. Defaults to the version in --config, else 1.0.0; when both are
        /// given they must be equal
        #[arg(short = 'v', long)]
        version: Option<String>,

        /// WASM file path (for WASM applications)
        #[arg(short = 'w', long)]
        wasm: Option<String>,

        /// WASM module file path (alias for --wasm)
        #[arg(long)]
        wasm_module: Option<String>,

        /// Application config file in app-config.toml format (strict: an unknown key or a
        /// tenant_id is an error). It is validated locally before anything is sent; the tenant
        /// always comes from the token. Without it the node's default spec is deployed
        #[arg(short = 'c', long)]
        config: Option<String>,
    },

    /// Invoke an actor (like AWS Lambda invoke)
    Invoke {
        /// Node address
        #[arg(short, long, default_value = "localhost:8000")]
        node: String,

        /// Actor ID
        #[arg(short, long)]
        actor: String,

        /// Message payload (JSON)
        #[arg(short, long)]
        payload: String,
    },

    /// List deployed applications
    List {
        /// Node address (gRPC and HTTP share a single port, e.g. localhost:8091)
        #[arg(short, long, default_value = "localhost:8000")]
        node: String,

        /// Print JSON (`ListApplicationsResponse` shape, snake_case)
        #[arg(long)]
        json: bool,
    },

    /// Undeploy an application (graceful shutdown)
    Undeploy {
        /// Node address
        #[arg(short, long, default_value = "localhost:8000")]
        node: String,

        /// Application ID
        #[arg(short, long)]
        app_id: String,
    },

    /// Firecracker VM management
    #[cfg(feature = "firecracker")]
    #[command(subcommand)]
    Vm(firecracker::VmCommands),

    /// Node status and health
    Status {
        /// Node address
        #[arg(short, long, default_value = "localhost:8000")]
        node: String,
    },

    /// API tokens of a node (create, list, revoke), signed for with the node's key file
    #[command(subcommand)]
    Token(token::TokenCommand),

    /// Node connectivity: connect, disconnect, list connected nodes
    #[command(subcommand)]
    Node(node::NodeCommands),

    /// Start a PlexSpaces node instance
    Start {
        /// Node ID (unique identifier for this node)
        #[arg(long, default_value = "node-1")]
        node_id: String,

        /// Listen address for gRPC server
        #[arg(long, default_value = "0.0.0.0:8000")]
        listen_addr: String,

        /// Release config file path (YAML format)
        /// If not provided, a default configuration will be created automatically
        #[arg(long, value_name = "FILE")]
        release_config: Option<String>,
    },

    /// Generate mTLS certificates for node-to-node authentication
    GenerateMtls {
        /// Output directory for certificates (default: ./certs)
        #[arg(short, long, default_value = "./certs")]
        output: String,

        /// CA common name (default: "PlexSpaces CA")
        #[arg(long, default_value = "PlexSpaces CA")]
        ca_common_name: String,

        /// Server common name (default: "PlexSpaces Server")
        #[arg(long, default_value = "PlexSpaces Server")]
        server_common_name: String,

        /// Validity in days for server certificate (default: 90)
        #[arg(long, default_value = "90")]
        validity_days: u32,
    },

    /// Generate default release configuration file
    GenerateReleaseConfig {
        /// Output file path (default: release.yaml)
        #[arg(short, long, default_value = "release.yaml")]
        output: String,

        /// Release name (default: "plexspaces-cluster")
        #[arg(long, default_value = "plexspaces-cluster")]
        release_name: String,

        /// Release version (default: "1.0.0")
        #[arg(long, default_value = "1.0.0")]
        release_version: String,

        /// Node ID (default: "node-1")
        #[arg(long, default_value = "node-1")]
        node_id: String,

        /// Listen address (default: "0.0.0.0:8000")
        #[arg(long, default_value = "0.0.0.0:8000")]
        listen_addr: String,
    },

    /// Create a JWT token for API authentication (tenant_id, roles, groups, is_admin)
    JwtCreate {
        #[command(flatten)]
        spec: security::JwtTokenSpec,

        /// Path to ES256 private key PEM file (default: PLEXSPACES_JWT_PRIVATE_KEY_FILE env var)
        #[arg(long, env = plexspaces_common::config_manager::ENV_JWT_PRIVATE_KEY_FILE)]
        private_key_file: Option<String>,
    },
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Deploy {
            node,
            app_id,
            version,
            wasm,
            wasm_module,
            config,
        } => {
            // Support both --wasm and --wasm-module flags
            let wasm_file = wasm.or(wasm_module);
            let (version, config) = (version.as_deref(), config.as_deref());
            application::deploy(&node, &app_id, version, wasm_file.as_deref(), config).await
        }
        Commands::Invoke {
            node,
            actor,
            payload,
        } => actor::invoke(&node, &actor, &payload).await,
        Commands::List { node, json } => application::list(&node, json).await,
        Commands::Undeploy { node, app_id } => application::undeploy(&node, &app_id).await,
        #[cfg(feature = "firecracker")]
        Commands::Vm(cmd) => firecracker::handle_vm_command(cmd).await,
        Commands::Status { node } => node::status(&node).await,
        Commands::Token(cmd) => token::handle(cmd).await,
        Commands::Node(cmd) => node::handle_node_command(cmd).await,
        Commands::Start {
            node_id,
            listen_addr,
            release_config,
        } => node::start(&node_id, &listen_addr, release_config.as_deref()).await,
        Commands::GenerateMtls {
            output,
            ca_common_name,
            server_common_name,
            validity_days,
        } => generate_mtls(output, ca_common_name, server_common_name, validity_days).await,
        Commands::GenerateReleaseConfig {
            output,
            release_name,
            release_version,
            node_id,
            listen_addr,
        } => {
            generate_release_config(output, release_name, release_version, node_id, listen_addr)
                .await
        }
        Commands::JwtCreate {
            spec,
            private_key_file,
        } => security::create_jwt_token(spec, private_key_file).await,
    }
}

/// `generate-mtls`: every setting is given (clap defaults), so each is passed as `Some`.
async fn generate_mtls(
    output: String,
    ca_common_name: String,
    server_common_name: String,
    validity_days: u32,
) -> Result<()> {
    security::generate_mtls_certificates(
        Some(std::path::PathBuf::from(output)),
        Some(ca_common_name),
        Some(server_common_name),
        Some(validity_days),
    )
    .await
}

/// `generate-release-config`: every setting is given (clap defaults), so each is passed as `Some`.
async fn generate_release_config(
    output: String,
    release_name: String,
    release_version: String,
    node_id: String,
    listen_addr: String,
) -> Result<()> {
    security::generate_release_config(
        Some(std::path::PathBuf::from(output)),
        Some(release_name),
        Some(release_version),
        Some(node_id),
        Some(listen_addr),
    )
    .await
}

/// Process-wide allocator (see the `jemalloc` feature in Cargo.toml).
#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> Result<()> {
    // Runtime sizing via env vars — operators can tune without recompiling.
    // Defaults: num_cpus for workers, 512 for blocking (Tokio defaults).
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .thread_name("plexspaces-runtime-worker");

    if let Ok(val) = std::env::var("PLEXSPACES_WORKER_THREADS") {
        // Tokio panics on 0, so a non-positive value is ignored like a non-numeric one.
        if let Some(n) = val.parse::<usize>().ok().filter(|n| *n > 0) {
            builder.worker_threads(n);
        }
    }
    if let Ok(val) = std::env::var("PLEXSPACES_MAX_BLOCKING_THREADS") {
        if let Some(n) = val.parse::<usize>().ok().filter(|n| *n > 0) {
            builder.max_blocking_threads(n);
        }
    }

    builder.build()?.block_on(async_main())
}
