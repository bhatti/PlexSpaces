// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Unit and integration tests for Firecracker VM Service

#[cfg(feature = "firecracker")]
mod firecracker_service_tests {
    use plexspaces_node::{Node, NodeBuilder};
    use plexspaces_test_utils::test_db::TestDb;
    use plexspaces_proto::firecracker::v1::{
        firecracker_vm_service_server::FirecrackerVmService, BootVmRequest, CreateVmRequest,
        DeployApplicationRequest, GetVmStateRequest, ListVmsRequest, StopVmRequest,
        UndeployApplicationRequest, VmConfig as ProtoVmConfig, VmState as ProtoVmState,
    };
    use plexspaces_services::firecracker_service::FirecrackerVmServiceImpl;
    use std::sync::Arc;
    use tonic::Request;

    /// Helper to create a test node
    async fn create_test_node() -> (TestDb, Arc<Node>) {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await;
        (test_db, Arc::new(node))
    }

    /// Helper to create Firecracker service
    fn create_service(_node: Arc<Node>) -> FirecrackerVmServiceImpl {
        FirecrackerVmServiceImpl::new()
    }

    /// Test: Create VM with valid configuration
    #[tokio::test]
    async fn test_create_vm_success() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let vm_config = ProtoVmConfig {
            vm_id: "test-vm-1".to_string(),
            vcpu_count: 2,
            mem_size_mib: 512,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let response = FirecrackerVmService::create_vm(&service, request).await;

        assert!(response.is_ok(), "Should create VM successfully");
        let response = response.unwrap().into_inner();
        assert!(response.success, "Response should indicate success");
        assert_eq!(response.vm_id, "test-vm-1");
        assert!(response.error.is_none(), "Should have no error");
    }

    /// Test: Create VM without configuration should fail
    #[tokio::test]
    async fn test_create_vm_missing_config() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: None,
        });

        let response = FirecrackerVmService::create_vm(&service, request).await;

        assert!(response.is_err(), "Should fail for missing config");
        let status = response.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    /// Test: Boot VM that doesn't exist should fail
    #[tokio::test]
    async fn test_boot_vm_not_found() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(BootVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "nonexistent-vm".to_string(),
        });

        let response = FirecrackerVmService::boot_vm(&service, request).await;

        assert!(response.is_err(), "Should fail for nonexistent VM");
        let status = response.unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    /// Test: Boot VM after creation runs the lifecycle (start, then boot)
    #[tokio::test]
    async fn test_boot_vm_after_creation() {
        let (_db, node) = create_test_node().await;
        // A binary that does not exist: the handler must reach the process spawn.
        let runtime = tempfile::tempdir().unwrap();
        let service = create_service(node)
            .with_firecracker_binary(runtime.path().join("no-such-firecracker"))
            .with_runtime_dir(runtime.path().join("run"));

        // Create VM first
        let vm_config = ProtoVmConfig {
            vm_id: "test-vm-2".to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let create_request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
        assert!(create_response.is_ok(), "Should create VM");

        let boot_request = Request::new(BootVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "test-vm-2".to_string(),
        });

        // The VM is found and its Firecracker process is started before it is booted; that
        // start fails because the binary does not exist. (The handler used to call `boot` on
        // a never-started VM and always fail with "Cannot boot VM in state Created".)
        let status = FirecrackerVmService::boot_vm(&service, boot_request)
            .await
            .expect_err("no Firecracker binary exists");
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "Failed to start VM");
    }

    /// Test: Get VM state for nonexistent VM
    #[tokio::test]
    async fn test_get_vm_state_not_found() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(GetVmStateRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "nonexistent-vm".to_string(),
        });

        let response = FirecrackerVmService::get_vm_state(&service, request).await;

        assert!(response.is_err(), "Should fail for nonexistent VM");
        let status = response.unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    /// Test: List VMs when empty
    #[tokio::test]
    async fn test_list_vms_empty() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(ListVmsRequest {
            request_id: ulid::Ulid::new().to_string(),
            states: vec![],
            node_id: String::new(),
            page_size: 10,
            page_token: String::new(),
        });

        let response = FirecrackerVmService::list_vms(&service, request).await;

        assert!(response.is_ok(), "Should succeed even with no VMs");
        let response = response.unwrap().into_inner();
        assert_eq!(response.vms.len(), 0, "Should have no VMs");
        assert_eq!(response.total_count, 0);
    }

    /// Test: List VMs after creating one
    #[tokio::test]
    async fn test_list_vms_with_vm() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        // Create a VM
        let vm_config = ProtoVmConfig {
            vm_id: "test-vm-3".to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let create_request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
        assert!(create_response.is_ok(), "Should create VM");

        // List VMs
        let list_request = Request::new(ListVmsRequest {
            request_id: ulid::Ulid::new().to_string(),
            states: vec![],
            node_id: String::new(),
            page_size: 10,
            page_token: String::new(),
        });

        let list_response = FirecrackerVmService::list_vms(&service, list_request).await;
        assert!(list_response.is_ok(), "Should list VMs");
        let list_response = list_response.unwrap().into_inner();
        assert_eq!(list_response.vms.len(), 1, "Should have one VM");
        assert_eq!(list_response.total_count, 1);
        assert_eq!(list_response.vms[0].vm_id, "test-vm-3");
    }

    /// Test: List VMs with state filter
    #[tokio::test]
    async fn test_list_vms_with_state_filter() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        // Create a VM
        let vm_config = ProtoVmConfig {
            vm_id: "test-vm-4".to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let create_request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
        assert!(create_response.is_ok(), "Should create VM");

        // List VMs with state filter (Created state)
        let list_request = Request::new(ListVmsRequest {
            request_id: ulid::Ulid::new().to_string(),
            states: vec![ProtoVmState::VmStateCreated as i32],
            node_id: String::new(),
            page_size: 10,
            page_token: String::new(),
        });

        let list_response = FirecrackerVmService::list_vms(&service, list_request).await;
        assert!(list_response.is_ok(), "Should list VMs");
        let list_response = list_response.unwrap().into_inner();
        // Should find the VM in Created state
        assert!(
            list_response.vms.len() >= 1,
            "Should find VM in Created state"
        );
    }

    /// Test: Deploying to an unknown VM is UNIMPLEMENTED and does not create the VM
    #[tokio::test]
    async fn test_deploy_application_is_unimplemented_and_creates_no_vm() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(DeployApplicationRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "new-vm-1".to_string(),
            application_id: "app-1".to_string(),
            application_bundle: vec![],
            application_config_json: String::new(),
        });

        let status = FirecrackerVmService::deploy_application(&service, request)
            .await
            .expect_err("deployment into a VM is not implemented");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        assert_eq!(
            status.message(),
            "VM application deployment is not implemented"
        );

        let list = FirecrackerVmService::list_vms(&service, Request::new(ListVmsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(list.total_count, 0, "an unknown vm_id must not create a VM");
    }

    /// Test: Deploy application to existing VM is UNIMPLEMENTED
    #[tokio::test]
    async fn test_deploy_application_to_existing_vm() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        // Create VM first
        let vm_config = ProtoVmConfig {
            vm_id: "existing-vm-1".to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let create_request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
        assert!(create_response.is_ok(), "Should create VM");

        // Deploy application to existing VM
        let deploy_request = Request::new(DeployApplicationRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "existing-vm-1".to_string(),
            application_id: "app-2".to_string(),
            application_bundle: vec![],
            application_config_json: String::new(),
        });

        let status = FirecrackerVmService::deploy_application(&service, deploy_request)
            .await
            .expect_err("deployment into a VM is not implemented");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    /// Test: Undeploy application is UNIMPLEMENTED, not a silent success
    #[tokio::test]
    async fn test_undeploy_application() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(UndeployApplicationRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "vm-1".to_string(),
            application_id: "app-1".to_string(),
            force: false,
        });

        let status = FirecrackerVmService::undeploy_application(&service, request)
            .await
            .expect_err("undeployment from a VM is not implemented");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    /// Test: Stop VM that doesn't exist
    #[tokio::test]
    async fn test_stop_vm_not_found() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        let request = Request::new(StopVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "nonexistent-vm".to_string(),
            force: false,
        });

        let response = FirecrackerVmService::stop_vm(&service, request).await;

        assert!(response.is_err(), "Should fail for nonexistent VM");
        let status = response.unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    /// Test: Stop VM after creation
    #[tokio::test]
    async fn test_stop_vm_after_creation() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        // Create VM first
        let vm_config = ProtoVmConfig {
            vm_id: "test-vm-stop".to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            boot_source: None,
            rootfs: None,
            drives: vec![],
            network_interfaces: vec![],
            metadata: None,
            limits: None,
            smt: false,
            track_dirty_pages: false,
        };

        let create_request = Request::new(CreateVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            config: Some(vm_config),
        });

        let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
        assert!(create_response.is_ok(), "Should create VM");

        // Stop VM
        let stop_request = Request::new(StopVmRequest {
            request_id: ulid::Ulid::new().to_string(),
            vm_id: "test-vm-stop".to_string(),
            force: false,
        });

        // A VM that never started has no process to stop: stopping releases it.
        let response = FirecrackerVmService::stop_vm(&service, stop_request)
            .await
            .expect("stopping a created VM succeeds")
            .into_inner();
        assert!(response.success);
    }

    /// Test: Multiple VMs can be created and listed
    #[tokio::test]
    async fn test_multiple_vms() {
        let (_db, node) = create_test_node().await;
        let service = create_service(node);

        // Create multiple VMs
        for i in 1..=3 {
            let vm_config = ProtoVmConfig {
                vm_id: format!("multi-vm-{}", i),
                vcpu_count: 1,
                mem_size_mib: 256,
                boot_source: None,
                rootfs: None,
                drives: vec![],
                network_interfaces: vec![],
                metadata: None,
                limits: None,
                smt: false,
                track_dirty_pages: false,
            };

            let create_request = Request::new(CreateVmRequest {
                request_id: ulid::Ulid::new().to_string(),
                config: Some(vm_config),
            });

            let create_response = FirecrackerVmService::create_vm(&service, create_request).await;
            assert!(create_response.is_ok(), "Should create VM {}", i);
        }

        // List all VMs
        let list_request = Request::new(ListVmsRequest {
            request_id: ulid::Ulid::new().to_string(),
            states: vec![],
            node_id: String::new(),
            page_size: 10,
            page_token: String::new(),
        });

        let list_response = FirecrackerVmService::list_vms(&service, list_request).await;
        assert!(list_response.is_ok(), "Should list VMs");
        let list_response = list_response.unwrap().into_inner();
        assert_eq!(list_response.vms.len(), 3, "Should have 3 VMs");
        assert_eq!(list_response.total_count, 3);
    }
}
