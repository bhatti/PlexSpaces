# plexspaces-firecracker - Firecracker microVM lifecycle control

**Purpose**: Create, boot, pause, resume, stop, health-check, and discover Firecracker microVMs on the local host from Rust.

## Status

This crate is the host-side VM lifecycle layer only. **Phase 0 (host safety) is done; the VM product is not built.**

- The unit of isolation decided for PlexSpaces is one VM per **application** (not per actor). See the Firecracker integration design (archived, not published).
- There is **no in-VM PlexSpaces runtime** yet: nothing in this repository starts a node, loads WASM modules, or runs actors inside a booted VM. `ApplicationDeployment::deploy()` only creates a VM, starts the Firecracker process, and boots it; its `application_id` is not used.
- The gRPC `FirecrackerVmService` (`proto/plexspaces/v1/firecracker/firecracker.proto`, implemented in `crates/services/src/firecracker_service/`) is built by the node only with the opt-in `firecracker` feature and is **not registered** on the gRPC server. The node's policy table lists every one of its methods as `SystemOnly` with no node access, so it denies every caller even if it is registered later by mistake. Its `DeployApplication` / `UndeployApplication` RPCs answer `UNIMPLEMENTED`.
- The `plexspaces vm start|stop|list|status` CLI (feature `firecracker` of `plexspaces-cli`) drives this crate directly and is the only operator entry point. See the [CLI reference](../../docs/cli.md#firecracker-vm-management).
- Boot time and memory figures are Firecracker design targets (for example 125 ms boot), not measurements taken from this crate.
- `FIRECRACKER_NO_SECCOMP=1` turns seccomp off (a warning is logged). There is no jailer or cgroup integration yet.

Firecracker needs a Linux host with KVM. On macOS (including Docker Desktop) it generally cannot run, but everything except the real microVM is tested against a fake Firecracker (see Testing).

## Host safety (Phase 0)

| Concern | Behavior |
|---|---|
| VM id | `^[A-Za-z0-9_-]{1,64}$` (a ULID fits). Checked by `VmConfig::validate()`, which `FirecrackerVm::create`, the gRPC handlers and the CLI call. Drive and interface ids use the same rule because they are placed in Firecracker REST paths. |
| Size | `vcpu_count` 1-32 and `mem_size_mib` 128-32768, as `u32` end to end (the proto `buf.validate` ranges). Nothing is truncated to a byte. |
| Files | Never in `/tmp`. Everything lives in the per-node runtime directory (below), mode 0700, one 0700 subdirectory per VM. |
| Deleting | Every removal canonicalizes the parent and proves it is inside the runtime directory. A symlink planted at the final component is unlinked, never followed. A VM directory that is a symlink, owned by another user, or accessible by others is refused. |
| Discovery | `VmRegistry` reads only the runtime directory and trusts a VM only if its directory is private and `api.sock` is a real socket owned by this user. It does not scan `/tmp`. |
| Process | `kill_on_drop`, own process group, stdout/stderr to `firecracker.log` (a pipe nobody reads would stall the guest console). Killed, with socket, pid file and TAP devices removed, on every error between spawn and a successful start, including a cancelled start. `Drop` never blocks. |
| Waiting | Socket readiness, early exit and boot are bounded by `VmTimeouts` and end as soon as the event happens (process exit, socket accepting connections, instance `Running`). |
| TAP names | `tap-` plus 11 hex digits of a stable hash of the whole VM id and interface index: always 15 ASCII characters, never panics, no prefix collisions. A name claim in the runtime directory turns a hash collision into an error. A TAP device the VM created is deleted when it stops. |
| Images | Kernel, rootfs and boot arguments are trusted configuration (defaults, the CLI, or a config file), never gRPC request fields. |

### Runtime directory

`PLEXSPACES_FIRECRACKER_RUNTIME_DIR` (absolute path), else `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else `$HOME/.plexspaces/run/firecracker`. With none of them set, starting a VM fails; there is no shared fallback. `FirecrackerVm::set_runtime_dir` overrides it per VM.

```text
<root>/                  0700
  <vm_id>/               0700
    api.sock             Firecracker REST API
    firecracker.pid      pid (0600)
    firecracker.log      stdout and stderr (0600)
  .taps/<tap_name>       0600, holds the owning vm_id
```

The node has no data/run directory setting of its own yet, so this crate resolves the directory itself. The threat model is another local user; a process running as the same user can already signal the node.

## Key components

### Configuration (`src/config.rs`)

- `VmConfig`: `vm_id`, `vcpu_count` (`u32`), `mem_size_mib`, `kernel_image_path`, `boot_args`, `rootfs`, `network_interfaces`, `socket_path` (empty, or the runtime-dir socket; anything else is refused at start). `VmConfig::default()` points at `/var/lib/firecracker/vmlinux` and `/var/lib/firecracker/rootfs.ext4`. `serde` rejects unknown fields and fills missing ones from the defaults.
- `DriveConfig` (`drive_id`, `is_root_device`, `path_on_host`, `is_read_only`), `NetworkInterfaceConfig` (`iface_id`, `host_dev_name`, `guest_mac`). An empty `host_dev_name` (`NetworkInterfaceConfig::managed_tap()`) makes the VM create and later delete its own TAP device.
- Firecracker API request types: `MachineConfig`, `BootSource`, `Drive`, `NetworkInterface`, `RateLimiter`, `TokenBucket`.

### API client (`src/api_client.rs`)

`FirecrackerApiClient` talks to the Firecracker REST API over its Unix socket:
`set_machine_config`, `set_boot_source`, `attach_drive`, `attach_network_interface`, `start_instance`, `pause_instance`, `resume_instance`, `send_ctrl_alt_del`, `get_instance_info`.

### VM lifecycle (`src/vm.rs`)

`FirecrackerVm` wraps one Firecracker process: `create`, `start_firecracker`, `boot`, `pause`, `resume`, `stop`, `wait_for_exit`, `state`, `vm_id`, `config`, `pid`, `runtime_paths`, plus `set_firecracker_binary` (default `/usr/bin/firecracker`), `set_runtime_dir`, `set_tap_devices`, `set_timeouts` and `disable_seccomp` / `enable_seccomp`. The request order of `start_firecracker` + `boot` is `PUT /machine-config`, `/boot-source`, `/drives/{id}`, `/network-interfaces/{id}`, then `PUT /actions` (`InstanceStart`) and `GET /` until `Running`. `stop` sends Ctrl+Alt+Del to a booted VM, waits up to `VmTimeouts::stop_grace`, then kills. `VmState` models the lifecycle (`Created`, `Ready`, `Booting`, `Running`, `Paused`, `Stopping`, `Stopped`, `Failed`).

### Runtime directory (`src/runtime_dir.rs`)

`RuntimeDir` creates and verifies the directory, derives per-VM paths, removes files only inside it, records the pid, and claims TAP names.

### Networking (`src/network.rs`)

`TapDevices` (`create`, `delete`) with `IpTapDevices` (`ip tuntap`, needs root or `CAP_NET_ADMIN`) and `NoopTapDevices` (tests, any platform). `tap_name_for` / `generate_tap_name` derive names. `create_tap_device` and `delete_tap_device` are the `IpTapDevices` shortcuts. The code does not create a host bridge or assign IP addresses; connecting the TAP devices to a network is host configuration.

### Health monitoring (`src/health.rs`)

`VmHealthMonitor::new(vm, interval)` polls the VM state and the API (`get_instance_info()`) and calls `set_health_event_callback` on the first check and on every change. It holds no restart logic and nothing consumes its events yet: when the VM product is built it is to emit VM-exit events into the **application supervisor**, which owns restart policy (the VM-only `VmSupervisor` was removed as a duplicate).

### VM registry (`src/vm_registry.rs`)

`VmRegistry::new(RuntimeDir)` / `open_default()`: `discover_vms`, `find_vm`, `get_vm_socket_path`, and `stop_vm(vm_id, grace)`, which stops a VM started by any process (Ctrl+Alt+Del, a bounded wait for the socket to close, then SIGKILL of the recorded pid). `register_in_object_registry` publishes a VM as an `ObjectType::Vm` entry in the object registry.

### Application deployment (`src/application_deployment.rs`)

`ApplicationDeployment::new(app_id).with_vm_config(cfg).deploy()` creates the VM, starts Firecracker, and boots it. It requires a VM config and returns the booted `FirecrackerVm`. It does not install or start the application inside the VM.

## Usage

### Create and boot a VM

```rust
use plexspaces_firecracker::{FirecrackerVm, VmConfig};

let vm_config = VmConfig {
    vm_id: "vm-001".to_string(),
    vcpu_count: 1,
    mem_size_mib: 256,
    ..Default::default()
};

let mut vm = FirecrackerVm::create(vm_config).await?; // validates the config
vm.start_firecracker().await?;
vm.boot().await?;
// ... later
vm.stop().await?;
```

## Testing

```bash
# Unit tests (no Firecracker needed)
cargo test -p plexspaces-firecracker --lib

# Integration tests (single binary, tests/all_tests.rs). No KVM needed: the lifecycle,
# cleanup and timeout tests run against the fake Firecracker.
cargo test -p plexspaces-firecracker --test all_tests

# Tests that need a real Firecracker, KVM, a kernel and a rootfs (and root for TAP devices)
# are #[ignore]d with their requirement; run them on a prepared Linux host:
cargo test -p plexspaces-firecracker --test all_tests -- --ignored --test-threads=1
```

`tests/fake_firecracker/main.rs` builds the `fake-firecracker` binary: it takes `--api-sock <path>` like Firecracker, serves the REST API on that socket, records every request to a log, and can be told to exit early, never open its socket, reject a request, never report `Running`, crash after `InstanceStart`, or ignore Ctrl+Alt+Del. Its behavior comes from `fake-firecracker.json` in the runtime root, and it holds a connection to a socket the test listens on, so a test sees end-of-file exactly when the process is gone (no sleeps, no pid polling). The real-Firecracker helper `firecracker_available()` also requires `/dev/kvm` access.

## Prerequisites (for real VMs)

- Linux with KVM
- Firecracker binary (default path `/usr/bin/firecracker`)
- Kernel image and root filesystem (see the [Firecracker getting-started guide](https://github.com/firecracker-microvm/firecracker/blob/main/docs/getting-started.md))
- Root or `CAP_NET_ADMIN` for TAP devices

## References

- [Firecracker API specification](https://github.com/firecracker-microvm/firecracker/blob/main/src/firecracker/swagger/firecracker.yaml)
- Firecracker integration design (archived, not published)
- [Architecture](../../docs/architecture.md)
- [Services](../../docs/services.md#firecrackervmservice)
- [Security](../../docs/security.md)
- [CLI reference](../../docs/cli.md#firecracker-vm-management)
- [WASM runtime crate](../wasm-runtime/README.md)
