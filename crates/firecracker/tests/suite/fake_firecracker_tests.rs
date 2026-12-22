// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// VM lifecycle tests against the fake Firecracker (tests/fake_firecracker): no KVM needed.
//
// Nothing here sleeps or reads a clock to wait for the fake. The fake holds a connection to
// a unix socket the test listens on, so "the process is gone" is an end-of-file on that
// connection, and "the request arrived" is the request log, which the fake writes before it
// replies. The few timeouts that appear (socket, boot, grace) are bounds on operations that
// are made to never complete, so they cannot make a test flaky under load.

use async_trait::async_trait;
use plexspaces_firecracker::{
    network::validate_tap_name, tap_name_for, FirecrackerApiClient, FirecrackerError,
    FirecrackerVm, HealthStatus, NetworkInterfaceConfig, RuntimeDir, TapDevices, VmConfig,
    VmHealthMonitor, VmRegistry, VmState, VmTimeouts,
};
use serde_json::{json, Value};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::RwLock;
use tokio::time::timeout;

const FAKE_FIRECRACKER: &str = env!("CARGO_BIN_EXE_fake-firecracker");

/// Upper bound on waits that must succeed; it only turns a hang into a failure.
const HANG_GUARD: Duration = Duration::from_secs(30);

/// A bound on an operation the test makes impossible to complete.
const SHORT_BOUND: Duration = Duration::from_millis(150);

#[derive(Debug, Default)]
struct RecordingTaps {
    created: Mutex<Vec<String>>,
    deleted: Mutex<Vec<String>>,
}

#[async_trait]
impl TapDevices for RecordingTaps {
    async fn create(&self, tap_name: &str) -> Result<(), FirecrackerError> {
        validate_tap_name(tap_name)?;
        self.created.lock().unwrap().push(tap_name.to_string());
        Ok(())
    }

    async fn delete(&self, tap_name: &str) -> Result<(), FirecrackerError> {
        self.deleted.lock().unwrap().push(tap_name.to_string());
        Ok(())
    }
}

struct Harness {
    _tmp: tempfile::TempDir,
    runtime: RuntimeDir,
    liveness: UnixListener,
    taps: Arc<RecordingTaps>,
}

impl Harness {
    fn new() -> Self {
        Self::with(json!({}))
    }

    /// A harness whose fake firecracker behaves as `behavior` says; see the fake's docs.
    fn with(mut behavior: Value) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // A subdirectory: the runtime root must be created private by `RuntimeDir` itself.
        let runtime = RuntimeDir::open(tmp.path().join("r")).unwrap();
        let liveness_path = runtime.root().join("live.sock");
        let liveness = UnixListener::bind(&liveness_path).unwrap();
        behavior["request_log"] = json!(runtime.root().join("requests.log"));
        behavior["liveness_socket"] = json!(liveness_path);
        std::fs::write(
            runtime.root().join("fake-firecracker.json"),
            behavior.to_string(),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            runtime,
            liveness,
            taps: Arc::default(),
        }
    }

    fn root(&self) -> &Path {
        self.runtime.root()
    }

    fn config(&self, vm_id: &str) -> VmConfig {
        VmConfig {
            vm_id: vm_id.to_string(),
            vcpu_count: 2,
            mem_size_mib: 256,
            kernel_image_path: "/images/vmlinux".to_string(),
            boot_args: "console=ttyS0".to_string(),
            network_interfaces: vec![NetworkInterfaceConfig::managed_tap()],
            ..Default::default()
        }
    }

    async fn vm(&self, config: VmConfig) -> FirecrackerVm {
        let mut vm = FirecrackerVm::create(config).await.unwrap();
        vm.set_firecracker_binary(FAKE_FIRECRACKER);
        vm.set_runtime_dir(self.root());
        vm.set_tap_devices(self.taps.clone());
        vm
    }

    /// The next fake process to have started, as the connection it holds open.
    async fn next_process(&self) -> UnixStream {
        timeout(HANG_GUARD, self.liveness.accept())
            .await
            .expect("a fake firecracker process started")
            .unwrap()
            .0
    }

    /// Waits until the process behind `connection` is gone.
    async fn assert_exited(&self, mut connection: UnixStream) {
        let mut byte = [0u8; 1];
        let read = timeout(HANG_GUARD, connection.read(&mut byte))
            .await
            .expect("the fake firecracker process exits");
        assert_eq!(
            read.unwrap(),
            0,
            "the process is still holding its connection"
        );
    }

    /// `(method, path, body)` of every request the fake has answered, in order.
    fn requests(&self) -> Vec<(String, String, Value)> {
        let Ok(log) = std::fs::read_to_string(self.root().join("requests.log")) else {
            return Vec::new();
        };
        log.lines()
            .map(|line| {
                let entry: Value = serde_json::from_str(line).unwrap();
                let body =
                    serde_json::from_str(entry["body"].as_str().unwrap()).unwrap_or(Value::Null);
                (
                    entry["method"].as_str().unwrap().to_string(),
                    entry["path"].as_str().unwrap().to_string(),
                    body,
                )
            })
            .collect()
    }

    /// `"METHOD /path"` of every request except the state polls (`GET /`).
    fn calls(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .filter(|(method, path, _)| !(method == "GET" && path == "/"))
            .map(|(method, path, _)| format!("{method} {path}"))
            .collect()
    }

    fn vm_dir_exists(&self, vm_id: &str) -> bool {
        self.root().join(vm_id).exists()
    }
}

/// Short bounds for the waits a test makes impossible to complete. The socket bound stays
/// at its default: a start that must succeed has to outlast the process's start-up.
fn fast_timeouts() -> VmTimeouts {
    VmTimeouts {
        boot: SHORT_BOUND,
        stop_grace: SHORT_BOUND,
        ..VmTimeouts::default()
    }
}

// ----------------------------------------------------------------------------------------
// Request order and the happy path
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn a_full_lifecycle_sends_the_requests_in_order_and_cleans_up() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;

    vm.start_firecracker().await.unwrap();
    assert_eq!(vm.state(), VmState::Ready);
    let process = h.next_process().await;
    assert_eq!(
        h.calls(),
        [
            "PUT /machine-config",
            "PUT /boot-source",
            "PUT /drives/rootfs",
            "PUT /network-interfaces/eth0",
        ]
    );

    vm.boot().await.unwrap();
    assert_eq!(vm.state(), VmState::Running);
    vm.pause().await.unwrap();
    assert_eq!(vm.state(), VmState::Paused);
    vm.resume().await.unwrap();
    assert_eq!(vm.state(), VmState::Running);
    vm.stop().await.unwrap();
    assert_eq!(vm.state(), VmState::Stopped);

    assert_eq!(
        h.calls(),
        [
            "PUT /machine-config",
            "PUT /boot-source",
            "PUT /drives/rootfs",
            "PUT /network-interfaces/eth0",
            "PUT /actions",
            "PATCH /vm",
            "PATCH /vm",
            "PUT /actions",
        ]
    );
    let requests = h.requests();
    let start = requests.iter().position(|r| r.1 == "/actions").unwrap();
    assert_eq!(requests[start].2["action_type"], "InstanceStart");
    assert!(
        requests[start + 1..]
            .iter()
            .any(|r| r.0 == "GET" && r.1 == "/"),
        "boot polls the instance state"
    );
    let patches: Vec<&str> = requests
        .iter()
        .filter(|r| r.0 == "PATCH")
        .map(|r| r.2["state"].as_str().unwrap())
        .collect();
    assert_eq!(patches, ["Paused", "Resumed"]);
    assert_eq!(requests.last().unwrap().2["action_type"], "SendCtrlAltDel");

    // Bodies carry the configuration (vcpu_count as a number, not truncated to a byte).
    assert_eq!(requests[0].2["vcpu_count"], 2);
    assert_eq!(requests[0].2["mem_size_mib"], 256);
    assert_eq!(requests[1].2["kernel_image_path"], "/images/vmlinux");
    assert_eq!(requests[1].2["boot_args"], "console=ttyS0");
    assert_eq!(requests[2].2["is_root_device"], true);

    // The VM left nothing behind: process, directory, TAP device and its name claim.
    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
    let tap = tap_name_for("vm-1", 0);
    assert_eq!(*h.taps.created.lock().unwrap(), [tap.clone()]);
    assert_eq!(*h.taps.deleted.lock().unwrap(), [tap.clone()]);
    assert_eq!(requests[3].2["host_dev_name"], tap.as_str());
    assert!(!h.root().join(".taps").join(&tap).exists());
}

#[tokio::test]
async fn files_live_in_a_private_runtime_directory_never_in_tmp() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();

    let paths = vm.runtime_paths().unwrap().clone();
    assert!(paths.socket.starts_with(h.root()));
    assert_eq!(vm.config().socket_path, paths.socket.to_string_lossy());
    assert_eq!(
        std::fs::metadata(&paths.dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&paths.pid_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::read_to_string(&paths.pid_file).unwrap(),
        vm.pid().unwrap().to_string()
    );
    vm.stop().await.unwrap();
}

#[tokio::test]
async fn a_guest_power_off_ends_the_vm_and_releases_its_files() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    vm.boot().await.unwrap();

    let socket = vm.runtime_paths().unwrap().socket.clone();
    FirecrackerApiClient::new(&socket)
        .send_ctrl_alt_del()
        .await
        .unwrap();

    let status = timeout(HANG_GUARD, vm.wait_for_exit())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert_eq!(vm.state(), VmState::Stopped);
    assert!(!h.vm_dir_exists("vm-1"));
    assert_eq!(h.taps.deleted.lock().unwrap().len(), 1);
}

// ----------------------------------------------------------------------------------------
// Error paths between spawn and a stored child
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn a_process_that_exits_early_is_reported_with_its_output_and_leaves_nothing() {
    let h = Harness::with(json!({ "exit_before_socket": 3 }));
    let mut vm = h.vm(h.config("vm-1")).await;

    let error = vm.start_firecracker().await.unwrap_err();
    assert!(
        matches!(&error, FirecrackerError::VmCreationFailed(m) if m.contains("refusing to start") && m.contains("exit")),
        "{error}"
    );
    assert_eq!(vm.state(), VmState::Created);
    h.assert_exited(h.next_process().await).await;
    assert!(!h.vm_dir_exists("vm-1"));
    assert!(h.taps.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_socket_that_never_appears_times_out_and_the_process_is_killed() {
    let h = Harness::with(json!({ "never_bind": true }));
    let mut vm = h.vm(h.config("vm-1")).await;
    let bound = Duration::from_secs(60);
    vm.set_timeouts(VmTimeouts {
        socket_ready: bound,
        ..VmTimeouts::default()
    });

    // The start runs in its own task, which registers its 60 s bound before it first yields,
    // so by the time the process is up the bound is armed. Time is then moved past it
    // instead of waited out, and resumed before anything else waits on real I/O.
    let start = tokio::spawn(async move {
        let result = vm.start_firecracker().await;
        (vm, result)
    });
    let process = h.next_process().await;
    tokio::time::pause();
    tokio::time::advance(bound + Duration::from_secs(1)).await;
    tokio::time::resume();
    let (vm, result) = start.await.unwrap();

    let error = result.unwrap_err();
    assert!(
        matches!(&error, FirecrackerError::VmCreationFailed(m) if m.contains("not ready")),
        "{error}"
    );
    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
    assert_eq!(vm.state(), VmState::Created);
}

#[tokio::test]
async fn a_rejected_configuration_call_kills_the_process_and_removes_socket_and_tap() {
    for failing in [
        "PUT /machine-config",
        "PUT /boot-source",
        "PUT /drives/rootfs",
        "PUT /network-interfaces/eth0",
    ] {
        let h = Harness::with(json!({ "fail_on": [failing] }));
        let mut vm = h.vm(h.config("vm-1")).await;

        let error = vm.start_firecracker().await.unwrap_err();
        assert!(
            matches!(error, FirecrackerError::ConfigurationError(_)),
            "{failing}: {error}"
        );
        assert_eq!(vm.state(), VmState::Created, "{failing}");
        h.assert_exited(h.next_process().await).await;
        assert!(!h.vm_dir_exists("vm-1"), "{failing}");
        // The TAP device exists only once the API is up; wherever it was created, it is gone.
        assert_eq!(
            *h.taps.created.lock().unwrap(),
            *h.taps.deleted.lock().unwrap(),
            "{failing}"
        );
        assert!(
            !h.root()
                .join(".taps")
                .join(tap_name_for("vm-1", 0))
                .exists(),
            "{failing}"
        );
    }
}

#[tokio::test]
async fn a_failed_start_can_be_retried_in_the_same_runtime_directory() {
    let h = Harness::with(json!({ "fail_on": ["PUT /boot-source"] }));
    let mut vm = h.vm(h.config("vm-1")).await;
    assert!(matches!(
        vm.start_firecracker().await,
        Err(FirecrackerError::ConfigurationError(_))
    ));
    h.assert_exited(h.next_process().await).await;

    // The fix of the cause (here: the fake stops failing) is all a retry needs.
    std::fs::write(
        h.root().join("fake-firecracker.json"),
        json!({
            "request_log": h.root().join("requests.log"),
            "liveness_socket": h.root().join("live.sock"),
        })
        .to_string(),
    )
    .unwrap();
    vm.start_firecracker().await.unwrap();
    assert_eq!(vm.state(), VmState::Ready);
    vm.stop().await.unwrap();
}

#[tokio::test]
async fn a_cancelled_start_does_not_orphan_the_process() {
    let h = Harness::with(json!({ "never_bind": true }));
    let mut vm = h.vm(h.config("vm-1")).await;

    // The select drops the start future as soon as the process is up, mid-start.
    let process = tokio::select! {
        _ = vm.start_firecracker() => unreachable!("the fake never opens its socket"),
        process = h.next_process() => process,
    };
    h.assert_exited(process).await;
    assert_eq!(vm.state(), VmState::Created);
}

// ----------------------------------------------------------------------------------------
// Boot, stop and drop
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn a_boot_that_never_reports_running_times_out_and_stop_releases_the_vm() {
    let h = Harness::with(json!({ "never_running": true }));
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.set_timeouts(fast_timeouts());
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;

    let error = vm.boot().await.unwrap_err();
    assert!(
        matches!(&error, FirecrackerError::VmBootFailed(m) if m.contains("Boot timeout")),
        "{error}"
    );
    assert_eq!(vm.state(), VmState::Failed);

    // A VM that never booted has nothing to shut down gracefully: stop kills at once.
    vm.stop().await.unwrap();
    assert_eq!(vm.state(), VmState::Stopped);
    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
}

#[tokio::test]
async fn a_process_that_crashes_during_boot_is_reported() {
    let h = Harness::with(json!({ "never_running": true, "exit_after_instance_start": 7 }));
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();

    let error = vm.boot().await.unwrap_err();
    assert!(
        matches!(&error, FirecrackerError::VmBootFailed(m) if m.contains("exited with status") && m.contains("during boot")),
        "{error}"
    );
    assert_eq!(vm.state(), VmState::Failed);
    vm.stop().await.unwrap();
    assert!(!h.vm_dir_exists("vm-1"));
}

#[tokio::test]
async fn a_guest_that_ignores_ctrl_alt_del_is_killed_after_the_grace_period() {
    let h = Harness::with(json!({ "ignore_ctrl_alt_del": true }));
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.set_timeouts(fast_timeouts());
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;
    vm.boot().await.unwrap();

    vm.stop().await.unwrap();
    assert_eq!(vm.state(), VmState::Stopped);
    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
    assert_eq!(h.calls().last().unwrap(), "PUT /actions");
}

#[tokio::test]
async fn stop_is_idempotent_and_valid_before_start() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.stop().await.unwrap();
    vm.stop().await.unwrap();
    assert_eq!(vm.state(), VmState::Stopped);
}

#[tokio::test]
async fn dropping_a_started_vm_kills_the_process_and_removes_its_files() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;
    let dir = vm.runtime_paths().unwrap().dir.clone();
    assert!(dir.exists());

    drop(vm);

    h.assert_exited(process).await;
    // Files are removed by Drop itself; the TAP device by a detached task.
    assert!(!dir.exists());
}

// ----------------------------------------------------------------------------------------
// Host-path safety
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn starting_a_second_vm_with_a_live_id_is_refused_and_leaves_the_first_alone() {
    let h = Harness::new();
    let mut first = h.vm(h.config("vm-1")).await;
    first.start_firecracker().await.unwrap();
    first.boot().await.unwrap();

    let mut second = h.vm(h.config("vm-1")).await;
    let error = second.start_firecracker().await.unwrap_err();
    assert!(
        matches!(&error, FirecrackerError::VmOperationFailed(m) if m.contains("already running")),
        "{error}"
    );
    assert_eq!(second.state(), VmState::Created);

    // The first VM still serves on the socket the second would have deleted.
    let registry = VmRegistry::new(RuntimeDir::open(h.root()).unwrap());
    assert_eq!(
        registry.find_vm("vm-1").await.unwrap().unwrap().state,
        VmState::Running
    );
    first.stop().await.unwrap();
}

#[tokio::test]
async fn a_socket_path_outside_the_runtime_directory_is_refused_and_nothing_is_deleted() {
    let h = Harness::new();
    let outside = h.root().join("victim.sock");
    std::fs::write(&outside, b"not yours").unwrap();
    // A sibling directory, to be sure the check is containment and not just a prefix.
    let mut config = h.config("vm-1");
    config.socket_path = outside.to_string_lossy().into_owned();
    let mut vm = h.vm(config).await;

    let error = vm.start_firecracker().await.unwrap_err();
    assert!(
        matches!(error, FirecrackerError::ConfigurationError(_)),
        "{error}"
    );
    assert!(outside.exists());
    assert!(h.requests().is_empty(), "no process was spawned");
    assert_eq!(vm.state(), VmState::Created);
}

#[tokio::test]
async fn a_symlink_planted_at_the_socket_path_is_unlinked_not_followed() {
    let h = Harness::new();
    let victim = h.root().join("victim");
    std::fs::write(&victim, b"keep").unwrap();
    let dir = h.root().join("vm-1");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&victim, dir.join("api.sock")).unwrap();

    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    vm.stop().await.unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
}

#[tokio::test]
async fn a_vm_directory_that_other_users_can_enter_is_refused() {
    let h = Harness::new();
    let dir = h.root().join("vm-1");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut vm = h.vm(h.config("vm-1")).await;
    let error = vm.start_firecracker().await.unwrap_err();
    assert!(
        matches!(error, FirecrackerError::InsecureRuntimeDir { .. }),
        "{error}"
    );
    assert!(h.requests().is_empty(), "no process was spawned");
}

#[tokio::test]
async fn a_vm_directory_that_is_a_symlink_is_refused() {
    let h = Harness::new();
    let elsewhere: PathBuf = h.root().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&elsewhere, h.root().join("vm-1")).unwrap();

    let mut vm = h.vm(h.config("vm-1")).await;
    let error = vm.start_firecracker().await.unwrap_err();
    assert!(
        matches!(error, FirecrackerError::InsecureRuntimeDir { .. }),
        "{error}"
    );
    assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());
}

// ----------------------------------------------------------------------------------------
// Registry and health monitor over the same runtime directory
// ----------------------------------------------------------------------------------------

#[tokio::test]
async fn the_registry_lists_only_trusted_vms_of_the_runtime_directory() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    let registry = VmRegistry::new(RuntimeDir::open(h.root()).unwrap());

    let found = registry.find_vm("vm-1").await.unwrap().unwrap();
    assert_eq!(found.state, VmState::Ready);
    assert_eq!(found.socket_path, vm.config().socket_path);
    vm.boot().await.unwrap();
    assert_eq!(
        registry.find_vm("vm-1").await.unwrap().unwrap().state,
        VmState::Running
    );

    // Not listed: a regular file called api.sock, a loose directory, a symlinked directory.
    let fake_dir = h.root().join("fake-1");
    std::fs::create_dir(&fake_dir).unwrap();
    std::fs::set_permissions(&fake_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(fake_dir.join("api.sock"), b"not a socket").unwrap();
    let loose = h.root().join("loose-1");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink(h.root().join("vm-1"), h.root().join("linked-1")).unwrap();

    let ids: Vec<String> = registry
        .discover_vms()
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.vm_id)
        .collect();
    assert_eq!(ids, ["vm-1"]);
    vm.stop().await.unwrap();
    assert!(registry.discover_vms().await.unwrap().is_empty());
}

#[tokio::test]
async fn stop_vm_shuts_a_vm_started_elsewhere_down_gracefully() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;
    vm.boot().await.unwrap();

    let registry = VmRegistry::new(RuntimeDir::open(h.root()).unwrap());
    registry.stop_vm("vm-1", HANG_GUARD).await.unwrap();

    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
    assert!(matches!(
        registry.stop_vm("vm-1", HANG_GUARD).await,
        Err(FirecrackerError::VmNotFound(_))
    ));
    // The owner of the process handle reaps it.
    let _ = timeout(HANG_GUARD, vm.wait_for_exit()).await.unwrap();
}

#[tokio::test]
async fn stop_vm_kills_by_recorded_pid_when_the_guest_ignores_ctrl_alt_del() {
    let h = Harness::with(json!({ "ignore_ctrl_alt_del": true }));
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;
    vm.boot().await.unwrap();

    let registry = VmRegistry::new(RuntimeDir::open(h.root()).unwrap());
    registry.stop_vm("vm-1", SHORT_BOUND).await.unwrap();

    h.assert_exited(process).await;
    assert!(!h.vm_dir_exists("vm-1"));
    let status = timeout(HANG_GUARD, vm.wait_for_exit())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
    assert_eq!(vm.state(), VmState::Failed);
}

#[tokio::test]
async fn the_health_monitor_sees_a_vm_whose_process_is_gone() {
    let h = Harness::new();
    let mut vm = h.vm(h.config("vm-1")).await;
    vm.start_firecracker().await.unwrap();
    let process = h.next_process().await;
    vm.boot().await.unwrap();
    let socket = vm.runtime_paths().unwrap().socket.clone();
    let vm = Arc::new(RwLock::new(vm));
    let monitor = VmHealthMonitor::new(vm.clone(), Duration::from_secs(1));

    assert_eq!(monitor.check_health().await, HealthStatus::Healthy);

    FirecrackerApiClient::new(&socket)
        .send_ctrl_alt_del()
        .await
        .unwrap();
    h.assert_exited(process).await;

    let status = monitor.check_health().await;
    assert!(
        matches!(&status, HealthStatus::Unhealthy(reason) if reason.contains("API unresponsive")),
        "{status:?}"
    );
    vm.write().await.stop().await.unwrap();
}
