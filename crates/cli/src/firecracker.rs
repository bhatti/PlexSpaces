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

//! Firecracker VM management commands
//!
//! ## Purpose
//! CLI commands for managing Firecracker VMs on this host:
//! - `start` - Start a Firecracker VM and keep it running until Ctrl-C (or SIGTERM), then stop it
//!   - `--config <FILE>` - VM settings (JSON, or YAML for `.yaml`/`.yml`)
//!   - `--app <WASM_FILE>` / `--node <ADDRESS>` - also deploy a WASM file **to that PlexSpaces
//!     node** once the VM is up. The application runs on the node, not inside the VM: there is
//!     no in-VM PlexSpaces runtime yet.
//! - `stop` - Stop a VM started by another process
//! - `list` - List the VMs of this host's runtime directory
//! - `status` - Get VM status
//!
//! ## Lifecycle
//! `start` runs in the foreground. The Firecracker process belongs to the CLI process, so it
//! cannot outlive it; instead of detaching, `start` waits and shuts the guest down when it is
//! interrupted. Run it under `systemd`, `tmux` or a container to keep a VM up. `stop` and
//! `status` work from any other shell: they find the VM through the runtime directory
//! (`PLEXSPACES_FIRECRACKER_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else
//! `~/.plexspaces/run/firecracker`).
//!
//! ## Example Usage
//! ```bash
//! # Start a VM (blocks; Ctrl-C stops it)
//! plexspaces vm start --id vm-001 --kernel /var/lib/firecracker/vmlinux \
//!   --rootfs /var/lib/firecracker/rootfs.ext4
//!
//! # Start a VM and deploy an application to a node
//! plexspaces vm start --id vm-001 --app app.wasm --node localhost:8000
//!
//! # From another shell
//! plexspaces vm status --id vm-001
//! plexspaces vm stop --id vm-001
//! ```

use anyhow::{Context, Result};
use clap::Subcommand;
use plexspaces_firecracker::{FirecrackerVm, VmConfig, VmRegistry};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long `vm stop` waits for the guest to power off, and then again after killing it.
const STOP_GRACE: Duration = Duration::from_secs(10);

#[derive(Subcommand)]
pub enum VmCommands {
    /// Start a Firecracker VM and keep it running until interrupted
    Start {
        /// VM ID (letters, digits, '-' and '_'; at most 64 characters)
        #[arg(short, long)]
        id: String,

        /// VM settings file (JSON, or YAML for .yaml/.yml): vcpu_count, mem_size_mib,
        /// kernel_image_path, boot_args, rootfs, network_interfaces. Missing settings take
        /// their defaults and unknown ones are an error. vm_id comes from --id and
        /// socket_path is always chosen by the CLI
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// Kernel image path (overrides the config file)
        #[arg(short, long)]
        kernel: Option<PathBuf>,

        /// Root filesystem path (overrides the config file)
        #[arg(short, long)]
        rootfs: Option<PathBuf>,

        /// Start a VM without deploying anything
        #[arg(long)]
        empty: bool,

        /// WASM file to deploy to the PlexSpaces node given by --node once the VM is up.
        /// The application runs on that node, not inside the VM
        #[arg(long)]
        app: Option<PathBuf>,

        /// Address of the PlexSpaces node that receives --app (e.g., localhost:8000).
        /// Required with --app
        #[arg(long)]
        node: Option<String>,
    },

    /// Stop a Firecracker VM started by another `vm start`
    Stop {
        /// VM ID
        #[arg(short, long)]
        id: String,
    },

    /// List running VMs
    List,

    /// Get VM status
    Status {
        /// VM ID
        #[arg(short, long)]
        id: String,
    },
}

pub async fn handle_vm_command(cmd: VmCommands) -> Result<()> {
    match cmd {
        VmCommands::Start {
            id,
            config,
            kernel,
            rootfs,
            empty,
            app,
            node,
        } => {
            start_vm(
                &id,
                config.as_deref(),
                kernel.as_deref(),
                rootfs.as_deref(),
                empty,
                app.as_deref(),
                node.as_deref(),
            )
            .await
        }
        VmCommands::Stop { id } => stop_vm(&id).await,
        VmCommands::List => list_vms().await,
        VmCommands::Status { id } => status_vm(&id).await,
    }
}

/// Reads a VM settings file: JSON, or YAML for `.yaml`/`.yml`.
fn load_vm_config(path: &Path) -> Result<VmConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read VM config {}", path.display()))?;
    let is_yaml = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext == "yaml" || ext == "yml");
    let config = if is_yaml {
        serde_yaml::from_str(&text).map_err(anyhow::Error::from)
    } else {
        serde_json::from_str(&text).map_err(anyhow::Error::from)
    };
    config.with_context(|| format!("Invalid VM config {}", path.display()))
}

/// The configuration to start: the file (or the defaults), then the command-line overrides.
/// The id is always `--id` and the socket is always the one the VM places in its runtime
/// directory, so neither can be pointed elsewhere by a file.
fn build_vm_config(
    vm_id: &str,
    config_file: Option<&Path>,
    kernel: Option<&Path>,
    rootfs: Option<&Path>,
) -> Result<VmConfig> {
    let mut config = match config_file {
        Some(path) => load_vm_config(path)?,
        None => VmConfig::default(),
    };
    config.vm_id = vm_id.to_string();
    config.socket_path.clear();
    if let Some(kernel) = kernel {
        config.kernel_image_path = kernel.to_string_lossy().into_owned();
    }
    if let Some(rootfs) = rootfs {
        config.rootfs.path_on_host = rootfs.to_string_lossy().into_owned();
    }
    config.validate().context("Invalid VM configuration")?;
    Ok(config)
}

async fn start_vm(
    vm_id: &str,
    config_path: Option<&Path>,
    kernel: Option<&Path>,
    rootfs: Option<&Path>,
    empty: bool,
    app: Option<&Path>,
    node_addr: Option<&str>,
) -> Result<()> {
    if empty && app.is_some() {
        return Err(anyhow::anyhow!("Cannot specify both --empty and --app"));
    }

    if app.is_some() && node_addr.is_none() {
        return Err(anyhow::anyhow!(
            "--node address is required when using --app flag"
        ));
    }

    let vm_config = build_vm_config(vm_id, config_path, kernel, rootfs)?;

    // OBSERVABILITY: Log VM start attempt
    tracing::info!(
        vm_id = %vm_id,
        empty = empty,
        has_app = app.is_some(),
        has_config = config_path.is_some(),
        kernel = %vm_config.kernel_image_path,
        rootfs = %vm_config.rootfs.path_on_host,
        "Starting Firecracker VM"
    );
    println!("🚀 Starting Firecracker VM: {}", vm_id);

    let mut vm = FirecrackerVm::create(vm_config)
        .await
        .context("Failed to create VM")?;
    println!("   ✓ VM created (state: {:?})", vm.state());

    // Spawn Firecracker and configure it, then boot the kernel.
    vm.start_firecracker()
        .await
        .context("Failed to start Firecracker")?;
    println!("   ✓ Firecracker started (pid {})", vm.pid().unwrap_or_default());
    if let Err(e) = vm.boot().await {
        // A VM that failed to boot still owns a process and files.
        let _ = vm.stop().await;
        return Err(anyhow::Error::from(e).context("Failed to boot VM"));
    }

    // OBSERVABILITY: Log successful VM start
    tracing::info!(
        vm_id = %vm_id,
        state = ?vm.state(),
        socket_path = %vm.config().socket_path,
        "Firecracker VM started successfully"
    );
    println!("✅ VM started: {}", vm_id);
    println!("   State: {:?}", vm.state());
    println!("   Socket: {}", vm.config().socket_path);

    let outcome = run_until_stopped(&mut vm, app, node_addr).await;
    // Releases the process, socket and TAP devices whichever way the run ended.
    if let Err(e) = vm.stop().await {
        tracing::warn!(vm_id = %vm_id, error = %e, "Failed to stop VM cleanly");
    }
    outcome
}

/// Deploys `--app` when given, then keeps the VM up until the guest powers off or the CLI is
/// asked to stop.
async fn run_until_stopped(
    vm: &mut FirecrackerVm,
    app: Option<&Path>,
    node_addr: Option<&str>,
) -> Result<()> {
    if let Some(app_path) = app {
        let node_addr = node_addr.expect("node address should be validated above");
        deploy_app_to_node(node_addr, vm.vm_id(), app_path).await?;
    }

    println!("   Running in the foreground; press Ctrl-C to stop the VM");
    tokio::select! {
        status = vm.wait_for_exit() => {
            let status = status.context("Failed to wait for the VM")?;
            println!("🛑 VM exited ({status})");
            if status.success() {
                Ok(())
            } else {
                Err(anyhow::anyhow!("Firecracker exited with {status}"))
            }
        }
        () = shutdown_signal() => {
            println!("🛑 Stopping VM {}", vm.vm_id());
            Ok(())
        }
    }
}

/// Completes on Ctrl-C or SIGTERM.
async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            // Without a SIGTERM handler, Ctrl-C alone still ends the wait.
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

/// Deploy application to the node via gRPC DeployApplication. The application runs on the
/// node at `node_addr`, not inside the VM.
async fn deploy_app_to_node(node_addr: &str, vm_id: &str, wasm_path: &Path) -> Result<()> {
    // OBSERVABILITY: Log app deployment to node
    tracing::info!(
        vm_id = %vm_id,
        node_addr = %node_addr,
        wasm_path = %wasm_path.display(),
        "Deploying application to node after Firecracker VM start"
    );
    println!(
        "   📦 Deploying app to node {}: {}",
        node_addr,
        wasm_path.display()
    );

    let wasm_bytes = std::fs::read(wasm_path)
        .with_context(|| format!("Failed to read WASM file: {}", wasm_path.display()))?;
    // The app name is the file name without its extension.
    let app_name = wasm_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("app");
    let request = app_deploy_request(vm_id, app_name, wasm_bytes);

    // Same client as `plexspaces deploy`: 5 MiB message limits (this call used tonic's 4 MiB
    // default before; a module between 4 and 5 MiB now deploys).
    let mut client = crate::application::connect_deploy_client(node_addr).await?;
    let response = client
        .deploy_application(tonic::Request::new(request))
        .await
        .context("Failed to deploy application via gRPC")?
        .into_inner();

    if !response.success {
        anyhow::bail!(
            "Application deployment failed: {}",
            response
                .error
                .unwrap_or_else(|| "Unknown error".to_string())
        );
    }

    println!("   ✅ App deployed to the node");
    println!("      Application ID: {}", response.application_id);
    println!("      Status: {:?}", response.status);

    Ok(())
}

/// The deploy request for `--app`: the CLI's default spec for the application, described as
/// deployed with the VM, and the module under the same name and version.
fn app_deploy_request(
    vm_id: &str,
    app_name: &str,
    wasm_bytes: Vec<u8>,
) -> plexspaces_proto::application::v1::DeployApplicationRequest {
    let mut spec = crate::application::default_app_spec(
        app_name,
        crate::application::DEFAULT_APP_VERSION,
    );
    spec.description = format!("Application deployed with VM {}", vm_id);
    let app_id = format!("{}-{}", vm_id, app_name);
    crate::application::build_deploy_request(&app_id, spec, Some(wasm_bytes))
}

async fn stop_vm(vm_id: &str) -> Result<()> {
    // OBSERVABILITY: Log VM stop attempt
    tracing::info!(
        vm_id = %vm_id,
        "Stopping Firecracker VM"
    );
    println!("🛑 Stopping Firecracker VM: {}", vm_id);

    // Ctrl+Alt+Del, a bounded wait for the process to exit, then SIGKILL as the fallback.
    VmRegistry::open_default()
        .context("Failed to open the VM runtime directory")?
        .stop_vm(vm_id, STOP_GRACE)
        .await
        .with_context(|| format!("Failed to stop VM {vm_id}"))?;

    // OBSERVABILITY: Log successful VM stop
    tracing::info!(
        vm_id = %vm_id,
        "Firecracker VM stopped successfully"
    );
    println!("✅ VM stopped: {}", vm_id);
    Ok(())
}

async fn list_vms() -> Result<()> {
    println!("📋 Listing Firecracker VMs:");

    let vms = VmRegistry::open_default()
        .context("Failed to open the VM runtime directory")?
        .discover_vms()
        .await
        .context("Failed to discover VMs")?;

    if vms.is_empty() {
        println!("   No running VMs found");
        return Ok(());
    }

    println!("   Found {} VM(s):", vms.len());
    for vm in vms {
        println!("   - {}: {:?} ({})", vm.vm_id, vm.state, vm.socket_path);
    }

    Ok(())
}

async fn status_vm(vm_id: &str) -> Result<()> {
    println!("📊 VM Status: {}", vm_id);

    let entry = VmRegistry::open_default()
        .context("Failed to open the VM runtime directory")?
        .find_vm(vm_id)
        .await
        .context("Failed to query VM registry")?;

    match entry {
        Some(vm) => {
            println!("   State: {:?}", vm.state);
            println!("   Socket: {}", vm.socket_path);

            // Try to get detailed info from API
            let client = plexspaces_firecracker::FirecrackerApiClient::new(&vm.socket_path);
            if let Ok(info) = client.get_instance_info().await {
                println!("   Firecracker State: {}", info.state);
                if !info.id.is_empty() {
                    println!("   Instance ID: {}", info.id);
                }
            }
        }
        None => {
            println!("   VM not found (not running or socket not accessible)");
            return Err(anyhow::anyhow!("VM {} not found", vm_id));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn the_app_request_is_the_default_spec_described_with_the_vm() {
        let request = app_deploy_request("vm-1", "calc", vec![9]);

        assert_eq!(request.application_id, "vm-1-calc");
        let mut expected = plexspaces_services::create_default_application_spec("calc", "1.0.0", None);
        expected.description = "Application deployed with VM vm-1".to_string();
        assert_eq!(request.config, Some(expected));
        assert_eq!(request.wasm_module.unwrap().module_bytes, [9]);
    }

    #[test]
    fn without_a_file_the_defaults_apply_with_the_given_id() {
        let config = build_vm_config("vm-1", None, None, None).unwrap();
        assert_eq!(config.vm_id, "vm-1");
        assert_eq!(config.vcpu_count, VmConfig::default().vcpu_count);
        assert!(config.socket_path.is_empty());
    }

    #[test]
    fn a_json_file_sets_the_vm_and_flags_override_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = write(
            &dir,
            "vm.json",
            r#"{"vcpu_count": 4, "mem_size_mib": 1024, "kernel_image_path": "/k1",
                "boot_args": "console=ttyS0 quiet",
                "rootfs": {"path_on_host": "/r1", "is_read_only": true},
                "network_interfaces": [{"iface_id": "eth0", "host_dev_name": "", "guest_mac": "AA:FC:00:00:00:09"}]}"#,
        );

        let config = build_vm_config("vm-2", Some(&file), None, None).unwrap();
        assert_eq!((config.vcpu_count, config.mem_size_mib), (4, 1024));
        assert_eq!(config.kernel_image_path, "/k1");
        assert_eq!(config.boot_args, "console=ttyS0 quiet");
        assert_eq!(config.rootfs.path_on_host, "/r1");
        assert!(config.rootfs.is_read_only);
        assert_eq!(config.network_interfaces.len(), 1);

        let overridden = build_vm_config(
            "vm-2",
            Some(&file),
            Some(Path::new("/k2")),
            Some(Path::new("/r2")),
        )
        .unwrap();
        assert_eq!(overridden.kernel_image_path, "/k2");
        assert_eq!(overridden.rootfs.path_on_host, "/r2");
        assert!(overridden.rootfs.is_read_only, "the rest of the drive keeps the file's settings");
    }

    #[test]
    fn a_yaml_file_is_read_by_extension() {
        let dir = tempfile::tempdir().unwrap();
        let file = write(&dir, "vm.yaml", "vcpu_count: 3\nmem_size_mib: 512\n");
        let config = build_vm_config("vm-3", Some(&file), None, None).unwrap();
        assert_eq!((config.vcpu_count, config.mem_size_mib), (3, 512));
    }

    #[test]
    fn the_id_and_socket_in_a_file_cannot_override_the_command_line_and_runtime_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = write(
            &dir,
            "vm.json",
            r#"{"vm_id": "../../evil", "socket_path": "/tmp/evil.sock"}"#,
        );
        let config = build_vm_config("vm-4", Some(&file), None, None).unwrap();
        assert_eq!(config.vm_id, "vm-4");
        assert!(config.socket_path.is_empty());
    }

    #[test]
    fn unknown_fields_bad_ranges_and_bad_ids_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let typo = write(&dir, "typo.json", r#"{"vcpus": 4}"#);
        assert!(build_vm_config("vm-5", Some(&typo), None, None).is_err());

        let too_big = write(&dir, "big.json", r#"{"vcpu_count": 256}"#);
        assert!(build_vm_config("vm-5", Some(&too_big), None, None).is_err());

        assert!(build_vm_config("../x", None, None, None).is_err());
        assert!(build_vm_config("vm-5", Some(&dir.path().join("missing.json")), None, None).is_err());
    }
}
