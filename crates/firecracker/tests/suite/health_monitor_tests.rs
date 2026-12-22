// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Tests for VM Health Monitoring

use plexspaces_firecracker::health::{HealthStatus, VmHealthMonitor};
use plexspaces_firecracker::{FirecrackerVm, VmConfig};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

#[tokio::test]
async fn test_health_monitor_creation() {
    // Test: Create health monitor for a VM
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();
    let vm_arc = Arc::new(RwLock::new(vm));

    let monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(5));
    assert_eq!(monitor.check_interval(), Duration::from_secs(5));
    assert!(!monitor.is_monitoring().await);
}

#[tokio::test]
async fn test_health_check_healthy_vm() {
    // Test: Health check on healthy VM should return Healthy
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();
    let vm_arc = Arc::new(RwLock::new(vm));

    let monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(5));

    // VM in Created state (not running) should be unhealthy
    let status = monitor.check_health().await;
    assert_eq!(
        status,
        HealthStatus::Unhealthy("VM not running yet".to_string())
    );
}

#[tokio::test]
#[ignore = "requires firecracker + /dev/kvm"]
async fn test_health_check_running_vm() {
    // Test: Health check on running VM should return Healthy
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        kernel_image_path: "/var/lib/firecracker/vmlinux".to_string(),
        rootfs: plexspaces_firecracker::config::DriveConfig {
            drive_id: "rootfs".to_string(),
            path_on_host: "/var/lib/firecracker/rootfs.ext4".to_string(),
            is_root_device: true,
            is_read_only: false,
        },
        ..Default::default()
    };

    let mut vm = FirecrackerVm::create(config).await.unwrap();
    vm.start_firecracker().await.unwrap();
    vm.boot().await.unwrap();

    let vm_arc = Arc::new(RwLock::new(vm));

    let monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(5));

    // Running VM should be healthy
    assert_eq!(monitor.check_health().await, HealthStatus::Healthy);
}

#[tokio::test]
async fn test_health_check_process_dead() {
    // Test: Health check when process is dead should return Unhealthy
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();
    let vm_arc = Arc::new(RwLock::new(vm));

    let monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(5));

    // Simulate process death (would need to actually kill process in real test)
    // For now, just test that monitor handles missing process
    let status = monitor.check_health().await;
    // Should detect process is not running (VM in Created state)
    assert!(matches!(status, HealthStatus::Unhealthy(_)));
}

#[tokio::test]
async fn test_health_check_api_unresponsive() {
    // Test: Health check when API is unresponsive should return Unhealthy
    // This would require mocking the API client or using a non-existent socket
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        socket_path: "/tmp/nonexistent-socket.sock".to_string(),
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();
    let vm_arc = Arc::new(RwLock::new(vm));

    let monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(5));

    // API should be unresponsive (socket doesn't exist)
    let status = monitor.check_health().await;
    // Should detect API is unresponsive
    assert!(matches!(status, HealthStatus::Unhealthy(_)));
}

#[tokio::test]
async fn test_health_monitor_start_stop() {
    // Test: Monitor can be started and stopped
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();
    let vm_arc = Arc::new(RwLock::new(vm));

    let mut monitor = VmHealthMonitor::new(vm_arc.clone(), Duration::from_secs(1));
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    monitor
        .set_health_event_callback(Arc::new(move |event| {
            let events_tx = events_tx.clone();
            Box::pin(async move {
                let _ = events_tx.send(event);
            })
        }))
        .await;

    // Time is paused once the VM exists, so the monitor's interval elapses on virtual time.
    tokio::time::pause();

    // Start monitoring (spawns background task)
    monitor.start_monitoring().await.unwrap();
    assert!(monitor.is_monitoring().await);

    // The first check reports its status as a change from none: a check has run.
    let first = tokio::time::timeout(Duration::from_secs(30), events_rx.recv())
        .await
        .expect("a health check runs within the hang guard")
        .expect("the monitor is still running");
    assert!(first.previous_status.is_none());
    assert!(
        matches!(first.status, HealthStatus::Unhealthy(_)),
        "a VM that was never booted is not healthy"
    );

    // Stop monitoring
    monitor.stop().await.unwrap();
    assert!(!monitor.is_monitoring().await);
}
