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

//! [`FirecrackerVmServiceImpl`]: the VM registry and the gRPC `FirecrackerVmService` handlers.
//!
//! ## Status
//! The node builds this service but does not register it, and the node's policy table denies
//! every caller on every method, so it is reachable by no one today. It exists so that a
//! future operator-only registration starts from honest handlers.
//!
//! ## What a caller may and may not choose
//! Kernel, root filesystem and boot arguments are host paths and kernel command lines. They
//! are never taken from a request: every VM boots the operator's defaults of
//! [`plexspaces_firecracker::VmConfig`]. A request that carries any of them (or drives,
//! interfaces or limits, which are not applied) is refused, not silently ignored.
//! Application deployment into a VM is not built and answers `UNIMPLEMENTED`.

use plexspaces_firecracker::{FirecrackerError, FirecrackerVm, VmConfig};
use plexspaces_proto::firecracker::v1::{
    firecracker_vm_service_server::FirecrackerVmService, BootVmRequest, BootVmResponse,
    CreateVmRequest, CreateVmResponse, DeployApplicationRequest, DeployApplicationResponse,
    GetVmStateRequest, GetVmStateResponse, ListVmsRequest, ListVmsResponse, PauseVmRequest,
    PauseVmResponse, ResumeVmRequest, ResumeVmResponse, StopVmRequest, StopVmResponse,
    UndeployApplicationRequest, UndeployApplicationResponse, VmConfig as ProtoVmConfig, VmInstance,
};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::RwLock;
use tonic::{Request, Response, Status};

use super::vm_state::map_vm_state_to_proto;

/// Message of the `UNIMPLEMENTED` status for the application RPCs.
const DEPLOYMENT_NOT_IMPLEMENTED: &str = "VM application deployment is not implemented";

/// Firecracker VM Service implementation
#[derive(Default)]
pub struct FirecrackerVmServiceImpl {
    /// Active VMs by VM ID
    vms: Arc<RwLock<HashMap<String, Arc<RwLock<FirecrackerVm>>>>>,

    /// Firecracker binary of new VMs; the crate default when unset
    firecracker_binary: Option<PathBuf>,

    /// Runtime directory of new VMs; the crate default when unset
    runtime_dir: Option<PathBuf>,
}

impl FirecrackerVmServiceImpl {
    /// Create new Firecracker VM Service
    pub fn new() -> Self {
        Self::default()
    }

    /// Use `path` as the Firecracker binary of VMs created from now on.
    pub fn with_firecracker_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.firecracker_binary = Some(path.into());
        self
    }

    /// Use `path` as the runtime directory of VMs created from now on.
    pub fn with_runtime_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(path.into());
        self
    }

    /// The registered VM, or `NOT_FOUND`.
    async fn find_vm(&self, vm_id: &str) -> Result<Arc<RwLock<FirecrackerVm>>, Status> {
        let vms = self.vms.read().await;
        Ok(vms
            .get(vm_id)
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?
            .clone())
    }
}

/// The wire status of a Firecracker error. Failures of the host side (process, files, API)
/// are logged in full and reported by category only, so host paths and process output do not
/// reach callers.
fn status_of(action: &str, error: &FirecrackerError) -> Status {
    match error {
        FirecrackerError::InvalidId { .. } | FirecrackerError::ConfigurationError(_) => {
            Status::invalid_argument(error.to_string())
        }
        FirecrackerError::VmNotFound(_) => Status::not_found(error.to_string()),
        FirecrackerError::VmOperationFailed(_) => Status::failed_precondition(error.to_string()),
        _ => {
            tracing::error!(action, error = %error, "Firecracker operation failed");
            Status::internal(format!("Failed to {action}"))
        }
    }
}

/// Refuses requests that carry settings this service does not take from callers.
fn reject_unsupported_settings(config: &ProtoVmConfig) -> Result<(), Status> {
    let mut supplied = Vec::new();
    if config.boot_source.is_some() {
        supplied.push("boot_source");
    }
    if config.rootfs.is_some() {
        supplied.push("rootfs");
    }
    if !config.drives.is_empty() {
        supplied.push("drives");
    }
    if !config.network_interfaces.is_empty() {
        supplied.push("network_interfaces");
    }
    if config.limits.is_some() {
        supplied.push("limits");
    }
    if config.metadata.is_some() {
        supplied.push("metadata");
    }
    if config.smt {
        supplied.push("smt");
    }
    if config.track_dirty_pages {
        supplied.push("track_dirty_pages");
    }
    if supplied.is_empty() {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "{} not accepted: kernel, root filesystem and boot arguments come from the \
             operator's configuration, and the other settings are not applied",
            supplied.join(", ")
        )))
    }
}

/// The wire view of a VM.
fn instance_of(vm_id: &str, vm: &FirecrackerVm) -> VmInstance {
    VmInstance {
        vm_id: vm_id.to_string(),
        state: map_vm_state_to_proto(vm.state()),
        config: Some(ProtoVmConfig {
            vm_id: vm_id.to_string(),
            vcpu_count: vm.config().vcpu_count,
            mem_size_mib: vm.config().mem_size_mib,
            ..Default::default()
        }),
        created_at: None,
        ..Default::default()
    }
}

#[tonic::async_trait]
impl FirecrackerVmService for FirecrackerVmServiceImpl {
    async fn create_vm(
        &self,
        request: Request<CreateVmRequest>,
    ) -> Result<Response<CreateVmResponse>, Status> {
        let req = request.into_inner();
        let request_id = req.request_id.clone();

        let vm_config = req
            .config
            .ok_or_else(|| Status::invalid_argument("VM configuration is required"))?;
        reject_unsupported_settings(&vm_config)?;

        let vm_id = vm_config.vm_id.clone();
        tracing::info!(vm_id = %vm_id, "Creating Firecracker VM");

        // Image paths and boot arguments are the operator's defaults, never the request's.
        let config = VmConfig {
            vm_id: vm_id.clone(),
            vcpu_count: vm_config.vcpu_count,
            mem_size_mib: vm_config.mem_size_mib,
            ..Default::default()
        };

        // Cheap early refusal so a duplicate does no create work; the check under the write lock
        // below stays, it is the one that settles two racing creates.
        if self.vms.read().await.contains_key(&vm_id) {
            return Err(Status::already_exists(format!(
                "VM {} already exists",
                vm_id
            )));
        }

        // Validates the id, vCPU count and memory.
        let mut vm = FirecrackerVm::create(config)
            .await
            .map_err(|e| status_of("create VM", &e))?;
        if let Some(binary) = &self.firecracker_binary {
            vm.set_firecracker_binary(binary);
        }
        if let Some(runtime_dir) = &self.runtime_dir {
            vm.set_runtime_dir(runtime_dir);
        }

        {
            let mut vms = self.vms.write().await;
            if vms.contains_key(&vm_id) {
                return Err(Status::already_exists(format!(
                    "VM {} already exists",
                    vm_id
                )));
            }
            vms.insert(vm_id.clone(), Arc::new(RwLock::new(vm)));
        }

        tracing::info!(vm_id = %vm_id, "VM created successfully");

        Ok(Response::new(CreateVmResponse {
            request_id,
            success: true,
            vm_id,
            // The socket is created by `BootVm` inside the node's private runtime directory
            // and is not part of the API.
            socket_path: String::new(),
            error: None,
        }))
    }

    async fn boot_vm(
        &self,
        request: Request<BootVmRequest>,
    ) -> Result<Response<BootVmResponse>, Status> {
        let req = request.into_inner();

        tracing::info!(vm_id = %req.vm_id, "Booting Firecracker VM");

        let vm = self.find_vm(&req.vm_id).await?;

        let mut vm_guard = vm.write().await;
        // A created VM has no Firecracker process yet: start it, then boot.
        if vm_guard.state() == plexspaces_firecracker::VmState::Created {
            vm_guard
                .start_firecracker()
                .await
                .map_err(|e| status_of("start VM", &e))?;
        }
        vm_guard.boot().await.map_err(|e| {
            tracing::error!(vm_id = %req.vm_id, error = %e, "Failed to boot VM");
            status_of("boot VM", &e)
        })?;

        let state = vm_guard.state();

        tracing::info!(vm_id = %req.vm_id, state = ?state, "VM booted successfully");

        Ok(Response::new(BootVmResponse {
            request_id: req.request_id.clone(),
            success: true,
            state: map_vm_state_to_proto(state),
            error: None,
        }))
    }

    async fn pause_vm(
        &self,
        request: Request<PauseVmRequest>,
    ) -> Result<Response<PauseVmResponse>, Status> {
        let req = request.into_inner();

        let vm = self.find_vm(&req.vm_id).await?;

        let mut vm_guard = vm.write().await;
        vm_guard
            .pause()
            .await
            .map_err(|e| status_of("pause VM", &e))?;

        let state = vm_guard.state();

        Ok(Response::new(PauseVmResponse {
            request_id: req.request_id.clone(),
            success: true,
            state: map_vm_state_to_proto(state),
            error: None,
        }))
    }

    async fn resume_vm(
        &self,
        request: Request<ResumeVmRequest>,
    ) -> Result<Response<ResumeVmResponse>, Status> {
        let req = request.into_inner();

        let vm = self.find_vm(&req.vm_id).await?;

        let mut vm_guard = vm.write().await;
        vm_guard
            .resume()
            .await
            .map_err(|e| status_of("resume VM", &e))?;

        let state = vm_guard.state();

        Ok(Response::new(ResumeVmResponse {
            request_id: req.request_id.clone(),
            success: true,
            state: map_vm_state_to_proto(state),
            error: None,
        }))
    }

    async fn stop_vm(
        &self,
        request: Request<StopVmRequest>,
    ) -> Result<Response<StopVmResponse>, Status> {
        let req = request.into_inner();

        tracing::info!(vm_id = %req.vm_id, force = req.force, "Stopping Firecracker VM");

        let vm = {
            let mut vms = self.vms.write().await;
            vms.remove(&req.vm_id)
                .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?
        };

        let mut vm_guard = vm.write().await;
        vm_guard.stop().await.map_err(|e| {
            tracing::error!(vm_id = %req.vm_id, error = %e, "Failed to stop VM");
            status_of("stop VM", &e)
        })?;

        tracing::info!(vm_id = %req.vm_id, "VM stopped successfully");

        Ok(Response::new(StopVmResponse {
            request_id: req.request_id.clone(),
            success: true,
            error: None,
        }))
    }

    async fn get_vm_state(
        &self,
        request: Request<GetVmStateRequest>,
    ) -> Result<Response<GetVmStateResponse>, Status> {
        let req = request.into_inner();

        let vm = self.find_vm(&req.vm_id).await?;

        let vm_guard = vm.read().await;

        Ok(Response::new(GetVmStateResponse {
            request_id: req.request_id.clone(),
            success: true,
            vm: Some(instance_of(&req.vm_id, &vm_guard)),
            error: None,
        }))
    }

    async fn list_vms(
        &self,
        request: Request<ListVmsRequest>,
    ) -> Result<Response<ListVmsResponse>, Status> {
        let req = request.into_inner();

        let vms = self.vms.read().await;
        let mut vm_instances = Vec::new();

        for (vm_id, vm) in vms.iter() {
            let vm_guard = vm.read().await;
            let instance = instance_of(vm_id, &vm_guard);

            // Filter by state if requested
            if !req.states.is_empty() && !req.states.contains(&instance.state) {
                continue;
            }
            vm_instances.push(instance);
        }

        let total_count = vm_instances.len() as u32;
        Ok(Response::new(ListVmsResponse {
            request_id: req.request_id.clone(),
            vms: vm_instances,
            next_page_token: String::new(),
            total_count,
        }))
    }

    async fn deploy_application(
        &self,
        request: Request<DeployApplicationRequest>,
    ) -> Result<Response<DeployApplicationResponse>, Status> {
        let req = request.into_inner();
        tracing::warn!(
            vm_id = %req.vm_id,
            application_id = %req.application_id,
            "Refusing to deploy an application into a VM: not implemented"
        );
        // Nothing runs inside a VM yet (no guest image, agent or cluster join), and an
        // unknown `vm_id` must not create a VM.
        Err(Status::unimplemented(DEPLOYMENT_NOT_IMPLEMENTED))
    }

    async fn undeploy_application(
        &self,
        request: Request<UndeployApplicationRequest>,
    ) -> Result<Response<UndeployApplicationResponse>, Status> {
        let req = request.into_inner();
        tracing::warn!(
            vm_id = %req.vm_id,
            application_id = %req.application_id,
            "Refusing to undeploy an application from a VM: not implemented"
        );
        Err(Status::unimplemented(DEPLOYMENT_NOT_IMPLEMENTED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::firecracker::v1::{
        BootSource as ProtoBootSource, Drive as ProtoDrive, NetworkInterface as ProtoNic,
        ResourceLimits, VmState as ProtoVmState,
    };
    use tonic::Code;

    /// A service whose VMs cannot spawn a process: the binary does not exist.
    fn service() -> (tempfile::TempDir, FirecrackerVmServiceImpl) {
        let tmp = tempfile::tempdir().unwrap();
        let service = FirecrackerVmServiceImpl::new()
            .with_firecracker_binary(tmp.path().join("no-such-firecracker"))
            .with_runtime_dir(tmp.path().join("r"));
        (tmp, service)
    }

    fn config(vm_id: &str) -> ProtoVmConfig {
        ProtoVmConfig {
            vm_id: vm_id.to_string(),
            vcpu_count: 2,
            mem_size_mib: 512,
            ..Default::default()
        }
    }

    async fn create(
        service: &FirecrackerVmServiceImpl,
        config: ProtoVmConfig,
    ) -> Result<Response<CreateVmResponse>, Status> {
        service
            .create_vm(Request::new(CreateVmRequest {
                request_id: String::new(),
                config: Some(config),
            }))
            .await
    }

    async fn list(service: &FirecrackerVmServiceImpl) -> ListVmsResponse {
        service
            .list_vms(Request::new(ListVmsRequest::default()))
            .await
            .unwrap()
            .into_inner()
    }

    #[tokio::test]
    async fn create_registers_a_created_vm_with_its_validated_size() {
        let (_tmp, service) = service();
        let response = create(&service, config("vm-1")).await.unwrap().into_inner();
        assert!(response.success);
        assert_eq!(response.vm_id, "vm-1");
        assert!(response.socket_path.is_empty());

        let state = service
            .get_vm_state(Request::new(GetVmStateRequest {
                vm_id: "vm-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let vm = state.vm.unwrap();
        assert_eq!(vm.state, ProtoVmState::VmStateCreated as i32);
        let reported = vm.config.unwrap();
        assert_eq!((reported.vcpu_count, reported.mem_size_mib), (2, 512));
    }

    #[tokio::test]
    async fn create_refuses_invalid_ids_and_sizes() {
        let (_tmp, service) = service();
        for id in ["", "../x", "/etc/passwd", "a/b", "é", &"x".repeat(65)] {
            let status = create(&service, config(id)).await.unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "{id:?}");
        }
        // Every out-of-range count is refused as it is (no u8 wrap).
        for vcpu in [0, 33, 256, u32::MAX] {
            let status = create(
                &service,
                ProtoVmConfig {
                    vcpu_count: vcpu,
                    ..config("vm-1")
                },
            )
            .await
            .unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "vcpu {vcpu}");
        }
        for mem in [0, 127, 32769] {
            let status = create(
                &service,
                ProtoVmConfig {
                    mem_size_mib: mem,
                    ..config("vm-1")
                },
            )
            .await
            .unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument, "mem {mem}");
        }
        assert!(list(&service).await.vms.is_empty());
    }

    #[tokio::test]
    async fn create_refuses_caller_supplied_host_paths_and_unapplied_settings() {
        let (_tmp, service) = service();
        let with = [
            ProtoVmConfig {
                boot_source: Some(ProtoBootSource {
                    kernel_image_path: "/etc/shadow".into(),
                    boot_args: "init=/bin/sh".into(),
                    ..Default::default()
                }),
                ..config("vm-1")
            },
            ProtoVmConfig {
                rootfs: Some(ProtoDrive {
                    path_on_host: "/etc".into(),
                    ..Default::default()
                }),
                ..config("vm-1")
            },
            ProtoVmConfig {
                drives: vec![ProtoDrive::default()],
                ..config("vm-1")
            },
            ProtoVmConfig {
                network_interfaces: vec![ProtoNic::default()],
                ..config("vm-1")
            },
            ProtoVmConfig {
                limits: Some(ResourceLimits::default()),
                ..config("vm-1")
            },
            ProtoVmConfig {
                smt: true,
                ..config("vm-1")
            },
        ];
        for config in with {
            let status = create(&service, config).await.unwrap_err();
            assert_eq!(status.code(), Code::InvalidArgument);
            assert!(
                status.message().contains("not accepted"),
                "{}",
                status.message()
            );
        }
        assert!(list(&service).await.vms.is_empty());
    }

    #[tokio::test]
    async fn create_refuses_a_duplicate_id_and_keeps_the_first_vm() {
        let (_tmp, service) = service();
        create(&service, config("vm-1")).await.unwrap();
        let status = create(&service, config("vm-1")).await.unwrap_err();
        assert_eq!(status.code(), Code::AlreadyExists);
        assert_eq!(list(&service).await.total_count, 1);
    }

    #[tokio::test]
    async fn create_without_a_config_is_invalid() {
        let (_tmp, service) = service();
        let status = service
            .create_vm(Request::new(CreateVmRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn boot_starts_firecracker_first_instead_of_failing_on_the_created_state() {
        let (_tmp, service) = service();
        create(&service, config("vm-1")).await.unwrap();

        let status = service
            .boot_vm(Request::new(BootVmRequest {
                vm_id: "vm-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();

        // The lifecycle reached the process spawn (which fails: no such binary). The old
        // handler called `boot` on a never-started VM and always answered "Cannot boot VM
        // in state Created".
        assert_eq!(status.code(), Code::Internal);
        assert_eq!(status.message(), "Failed to start VM");
        assert!(!status.message().contains("state Created"));
        // The VM is still there and still Created, so the operator can retry or stop it.
        let vms = list(&service).await;
        assert_eq!(vms.vms[0].state, ProtoVmState::VmStateCreated as i32);
    }

    #[tokio::test]
    async fn operations_on_unknown_vms_are_not_found() {
        let (_tmp, service) = service();
        let vm_id = "nope".to_string();
        let code = |status: Status| status.code();
        assert_eq!(
            code(
                service
                    .boot_vm(Request::new(BootVmRequest {
                        vm_id: vm_id.clone(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err()
            ),
            Code::NotFound
        );
        assert_eq!(
            code(
                service
                    .pause_vm(Request::new(PauseVmRequest {
                        vm_id: vm_id.clone(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err()
            ),
            Code::NotFound
        );
        assert_eq!(
            code(
                service
                    .resume_vm(Request::new(ResumeVmRequest {
                        vm_id: vm_id.clone(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err()
            ),
            Code::NotFound
        );
        assert_eq!(
            code(
                service
                    .stop_vm(Request::new(StopVmRequest {
                        vm_id: vm_id.clone(),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err()
            ),
            Code::NotFound
        );
        assert_eq!(
            code(
                service
                    .get_vm_state(Request::new(GetVmStateRequest {
                        vm_id,
                        ..Default::default()
                    }))
                    .await
                    .unwrap_err()
            ),
            Code::NotFound
        );
    }

    #[tokio::test]
    async fn pause_of_a_vm_that_is_not_running_is_a_failed_precondition() {
        let (_tmp, service) = service();
        create(&service, config("vm-1")).await.unwrap();
        let status = service
            .pause_vm(Request::new(PauseVmRequest {
                vm_id: "vm-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn stop_removes_the_vm_and_list_filters_by_state() {
        let (_tmp, service) = service();
        create(&service, config("vm-1")).await.unwrap();
        create(&service, config("vm-2")).await.unwrap();

        let created = service
            .list_vms(Request::new(ListVmsRequest {
                states: vec![ProtoVmState::VmStateCreated as i32],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.total_count, 2);
        let running = service
            .list_vms(Request::new(ListVmsRequest {
                states: vec![ProtoVmState::VmStateRunning as i32],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(running.total_count, 0);

        let stopped = service
            .stop_vm(Request::new(StopVmRequest {
                vm_id: "vm-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(stopped.success);
        let remaining = list(&service).await;
        assert_eq!(remaining.vms.len(), 1);
        assert_eq!(remaining.vms[0].vm_id, "vm-2");
    }

    #[tokio::test]
    async fn application_rpcs_are_unimplemented_and_never_create_a_vm() {
        let (_tmp, service) = service();

        let deploy = service
            .deploy_application(Request::new(DeployApplicationRequest {
                vm_id: "arbitrary-id".into(),
                application_id: "app-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(deploy.code(), Code::Unimplemented);
        assert_eq!(
            deploy.message(),
            "VM application deployment is not implemented"
        );

        let undeploy = service
            .undeploy_application(Request::new(UndeployApplicationRequest {
                vm_id: "arbitrary-id".into(),
                application_id: "app-1".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(undeploy.code(), Code::Unimplemented);

        assert!(list(&service).await.vms.is_empty());
    }
}
