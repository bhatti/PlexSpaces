// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Integration tests for VM registry

use plexspaces_firecracker::{FirecrackerError, RuntimeDir, VmRegistry};

fn registry() -> (tempfile::TempDir, VmRegistry) {
    let tmp = tempfile::tempdir().unwrap();
    let runtime = RuntimeDir::open(tmp.path().join("run")).unwrap();
    (tmp, VmRegistry::new(runtime))
}

#[tokio::test]
async fn test_vm_registry_discover_vms_empty() {
    // Test: Discover VMs when none are running
    let (_tmp, registry) = registry();
    assert!(registry.discover_vms().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_vm_registry_find_vm_not_found() {
    // Test: Find non-existent VM
    let (_tmp, registry) = registry();
    let result = registry.find_vm("non-existent-vm-id").await.unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn test_vm_registry_get_socket_path_not_found() {
    // Test: Get socket path for non-existent VM
    let (_tmp, registry) = registry();
    let result = registry
        .get_vm_socket_path("non-existent-vm-id")
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn test_vm_registry_rejects_ids_that_are_not_plain_names() {
    let (_tmp, registry) = registry();
    for id in ["../x", "/etc", "a/b", "", "é"] {
        assert!(
            matches!(
                registry.find_vm(id).await,
                Err(FirecrackerError::InvalidId { .. })
            ),
            "{id:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires firecracker + /dev/kvm"]
async fn test_vm_registry_discover_running_vm() {
    use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    use ulid::Ulid;

    let vm_id = Ulid::new().to_string();
    let config = VmConfig {
        vm_id: vm_id.clone(),
        vcpu_count: 1,
        mem_size_mib: 256,
        kernel_image_path: "/var/lib/firecracker/vmlinux".to_string(),
        rootfs: plexspaces_firecracker::config::DriveConfig {
            path_on_host: "/var/lib/firecracker/rootfs.ext4".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut vm = FirecrackerVm::create(config).await.unwrap();
    vm.start_firecracker().await.unwrap();
    vm.boot().await.unwrap();

    let registry = VmRegistry::open_default().unwrap();
    let vms = registry.discover_vms().await.unwrap();
    let found = vms.iter().find(|v| v.vm_id == vm_id);
    assert!(found.is_some(), "Should discover running VM");

    vm.stop().await.unwrap();
}
