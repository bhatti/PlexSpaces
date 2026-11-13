// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Integration tests for simplified Firecracker deployment

use plexspaces_firecracker::{FirecrackerError, FirecrackerVm, VmConfig, VmState};

#[tokio::test]
async fn test_simplified_vm_start_empty() {
    // Test: Create empty VM (framework only, no app); needs no Firecracker binary
    let vm_id = ulid::Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let result = FirecrackerVm::create(config).await;
    assert!(result.is_ok(), "Should create VM successfully");
}

#[tokio::test]
async fn test_simplified_vm_start_with_app() {
    // Test: Create VM with bundled app (WASM) sizing; needs no Firecracker binary
    let vm_id = ulid::Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        vcpu_count: 2,
        mem_size_mib: 512,
        ..Default::default()
    };

    let result = FirecrackerVm::create(config).await;
    assert!(result.is_ok(), "Should create VM with app config");
}

#[tokio::test]
async fn test_vm_boot_requires_start_firecracker_first() {
    let config = VmConfig {
        vm_id: ulid::Ulid::new().to_string(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let mut vm = FirecrackerVm::create(config).await.unwrap();
    assert_eq!(vm.state(), VmState::Created);

    // Booting a VM whose Firecracker process was never started is a state error
    assert!(matches!(
        vm.boot().await,
        Err(FirecrackerError::VmOperationFailed(_))
    ));
    assert_eq!(vm.state(), VmState::Created);
}

#[tokio::test]
#[ignore = "requires firecracker + /dev/kvm"]
async fn test_vm_lifecycle_simplified() {
    // Test: Complete lifecycle (create -> start -> boot -> stop)
    let vm_id = ulid::Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        vcpu_count: 1,
        mem_size_mib: 256,
        ..Default::default()
    };

    let mut vm = FirecrackerVm::create(config).await.unwrap();
    assert_eq!(vm.state(), VmState::Created);

    vm.start_firecracker().await.unwrap();
    vm.boot().await.unwrap();
    assert_eq!(vm.state(), VmState::Running);

    vm.stop().await.unwrap();
    assert_eq!(vm.state(), VmState::Stopped);
}

#[tokio::test]
async fn test_vm_list_and_status() {
    // Test: a created VM reports its state
    let vm_id = ulid::Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        ..Default::default()
    };

    let vm = FirecrackerVm::create(config).await.unwrap();

    assert_eq!(vm.state(), VmState::Created);
}

#[tokio::test]
#[ignore = "VM application deployment is not implemented (requires firecracker + /dev/kvm once it is)"]
async fn test_deploy_app_to_vm() {
    // Test: Deploy WASM app to running VM
    let vm_id = ulid::Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        ..Default::default()
    };

    let mut vm = FirecrackerVm::create(config).await.unwrap();
    vm.start_firecracker().await.unwrap();
    vm.boot().await.unwrap();

    // TODO: Test DeployApplication once a guest image and agent exist
    assert_eq!(vm.state(), VmState::Running);
}
