# plexspaces-firecracker

Starts, boots, pauses, stops, health-checks and discovers [Firecracker](https://firecracker-microvm.github.io/) microVMs on the local host.

## Status: partial

| Works | Not built |
|---|---|
| Host-side VM lifecycle: spawn the VMM, configure it over its REST API, boot, pause, resume, stop | Any PlexSpaces runtime **inside** a VM: no guest image, agent, WASM loading or cluster join |
| Host safety: private runtime dir, id validation, safe cleanup (below) | `ApplicationDeployment::deploy()` boots a bare VM; its `application_id` is unused |
| `plexspaces vm start\|stop\|list\|status` ([CLI](../../docs/cli.md#firecracker-vm-management), feature `firecracker`) | gRPC `FirecrackerVmService`: not registered by the node; every method is `SystemOnly`, so it denies all callers; deploy RPCs answer `UNIMPLEMENTED` |
| Test suite against a fake Firecracker (no KVM needed) | Jailer / cgroups. `FIRECRACKER_NO_SECCOMP=1` turns seccomp off (logged) |

The intended isolation unit is one VM per **application**, not per actor. Boot times such as 125 ms are Firecracker's own design targets, not measured here. Real VMs need Linux with KVM; on macOS only the fake-Firecracker tests run.

```mermaid
flowchart LR
  CLI["plexspaces vm ..."] --> VM[FirecrackerVm]
  CLI --> REG[VmRegistry]
  VM --> API[FirecrackerApiClient]
  API -- "REST over api.sock" --> FC[firecracker process]
  VM --> RD[RuntimeDir 0700]
  REG --> RD
  VM --> TAP[TapDevices]
  HM[VmHealthMonitor] --> VM
```

## Modules

| Module | Role |
|---|---|
| `config` | `VmConfig` (+ `validate()`), `DriveConfig`, `NetworkInterfaceConfig`, Firecracker API request types |
| `api_client` | `FirecrackerApiClient`: machine config, boot source, drives, NICs, start, pause/resume, Ctrl+Alt+Del, instance info |
| `vm` | `FirecrackerVm`: one VMM process. `create` → `start_firecracker` → `boot` → `stop`. `VmState`, `VmTimeouts` |
| `runtime_dir` | `RuntimeDir`: the per-node directory for sockets, pids, logs and TAP-name claims |
| `vm_registry` | `VmRegistry`: find VMs, `stop_vm` for a VM started by another process, publish as `ObjectType::Vm` |
| `network` | `TapDevices` trait: `IpTapDevices` (`ip tuntap`, needs root or `CAP_NET_ADMIN`), `NoopTapDevices` (tests) |
| `health` | `VmHealthMonitor`: polls state and API, fires a callback on change. No restart logic; nothing consumes it yet |

## Host safety

- **Ids** match `^[A-Za-z0-9_-]{1,64}$` (a ULID fits); vCPU 1-32, memory 128-32768 MiB. `VmConfig::validate()` runs in `FirecrackerVm::create`, the CLI and the gRPC handlers.
- **Files** are never in `/tmp`. Layout, all mode 0700 (files 0600):

```text
<root>/<vm_id>/api.sock | firecracker.pid | firecracker.log
<root>/.taps/<tap_name>          holds the owning vm_id
```

  `<root>` is `PLEXSPACES_FIRECRACKER_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/plexspaces/firecracker`, else `$HOME/.plexspaces/run/firecracker`; with none set, start fails.
- **Deleting** canonicalizes the parent and proves it is inside the root; a planted symlink is unlinked, never followed. A VM directory that is a symlink, foreign-owned or group/world accessible is refused. The threat model is another local user.
- **Processes** are `kill_on_drop` in their own process group, logging to `firecracker.log`. Any error between spawn and a successful start kills the process and removes the socket, pid file and TAP devices. `Drop` never blocks.
- **Waits** (socket ready, boot, stop) poll every `VmTimeouts::poll_interval` (20 ms) up to a bound (`VmTimeouts`), and end early if the Firecracker process exits.
- **TAP names** are `tap-` + 11 hex digits of a hash of the whole VM id and interface index (15 chars); a claim file turns a hash collision into an error. Leave `host_dev_name` empty (`NetworkInterfaceConfig::managed_tap()`) and the VM creates and deletes its own TAP. Bridges, addresses and NAT are host configuration.
- **Images**: kernel, rootfs and boot args are trusted config, never gRPC request fields.

## Example

```rust,ignore
use plexspaces_firecracker::{FirecrackerVm, VmConfig};

let cfg = VmConfig { vm_id: "vm-001".into(), vcpu_count: 1, mem_size_mib: 256, ..Default::default() };
let mut vm = FirecrackerVm::create(cfg).await?;   // validates
vm.start_firecracker().await?;                      // spawns /usr/bin/firecracker
vm.boot().await?;                                   // PUT machine-config, boot-source, drives, NICs, InstanceStart
vm.stop().await?;                                   // Ctrl+Alt+Del, wait stop_grace, then kill
```

Default kernel and rootfs are `/var/lib/firecracker/vmlinux` and `rootfs.ext4`; the binary defaults to `/usr/bin/firecracker` (`set_firecracker_binary`).

## Tests

```bash
cargo test -p plexspaces-firecracker --lib
cargo test -p plexspaces-firecracker --test all_tests          # fake Firecracker, no KVM
cargo test -p plexspaces-firecracker --test all_tests -- --ignored --test-threads=1   # real KVM host
```

`tests/fake_firecracker` serves the REST API on a socket, records requests, and can exit early, reject a request, never report `Running`, or crash after `InstanceStart`.

## Dependencies

`plexspaces-proto`, `plexspaces-actor` (object registry entry), `tokio`, `hyper-util`/`hyperlocal`/`reqwest`, `nix`. Used by `plexspaces-services` and `plexspaces-node` (both optional, feature `firecracker`) and `plexspaces-cli`.

See [Architecture](../../docs/architecture.md), [Services](../../docs/services.md#firecrackervmservice), [Security](../../docs/security.md).
