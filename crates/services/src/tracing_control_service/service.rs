// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The tracing toggle state and its gRPC and [`TracingGate`] faces.

use std::sync::atomic::{AtomicBool, Ordering};

use dashmap::DashMap;
use plexspaces_actor::TracingGate;
use plexspaces_proto::admin::v1::tracing_control_service_server::TracingControlService;
use plexspaces_proto::admin::v1::{
    DisableTracingRequest, DisableTracingResponse, EnableTracingRequest, EnableTracingResponse,
    GetTracingStatusRequest, GetTracingStatusResponse, TracingEntry, TracingTarget,
};
use tonic::{Request, Response, Status};

/// Runtime tracing toggle for actors.
#[derive(Debug)]
pub struct TracingControlServiceImpl {
    /// Master switch: TRACING_TARGET_ALL (default false).
    global_enabled: AtomicBool,
    /// Per-actor-type overrides: actor_type → enabled.
    enabled_types: DashMap<String, bool>,
    /// Per-actor-id overrides: actor_id → enabled.
    enabled_actors: DashMap<String, bool>,
}

impl TracingControlServiceImpl {
    /// Create with all tracing disabled.
    pub fn new() -> Self {
        Self {
            global_enabled: AtomicBool::new(false),
            enabled_types: DashMap::new(),
            enabled_actors: DashMap::new(),
        }
    }
}

impl Default for TracingControlServiceImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl TracingGate for TracingControlServiceImpl {
    /// Check order: actor_id override → actor_type override → global.
    /// All reads are lock-free DashMap `get` (~5 ns each).
    fn is_enabled(&self, actor_type: &str, actor_id: &str) -> bool {
        if let Some(v) = self.enabled_actors.get(actor_id) {
            return *v;
        }
        if let Some(v) = self.enabled_types.get(actor_type) {
            return *v;
        }
        self.global_enabled.load(Ordering::Relaxed)
    }
}

#[tonic::async_trait]
impl TracingControlService for TracingControlServiceImpl {
    async fn enable_tracing(
        &self,
        request: Request<EnableTracingRequest>,
    ) -> Result<Response<EnableTracingResponse>, Status> {
        let req = request.into_inner();
        let target =
            TracingTarget::try_from(req.target).unwrap_or(TracingTarget::TracingTargetUnspecified);
        match target {
            TracingTarget::TracingTargetAll | TracingTarget::TracingTargetUnspecified => {
                self.global_enabled.store(true, Ordering::Relaxed);
                tracing::info!("Tracing enabled globally");
            }
            TracingTarget::TracingTargetActorType => {
                if req.actor_type.is_empty() {
                    return Err(Status::invalid_argument(
                        "actor_type required for ACTOR_TYPE target",
                    ));
                }
                self.enabled_types.insert(req.actor_type.clone(), true);
                tracing::info!(actor_type = %req.actor_type, "Tracing enabled for actor type");
            }
            TracingTarget::TracingTargetActorId => {
                if req.actor_id.is_empty() {
                    return Err(Status::invalid_argument(
                        "actor_id required for ACTOR_ID target",
                    ));
                }
                self.enabled_actors.insert(req.actor_id.clone(), true);
                tracing::info!(actor_id = %req.actor_id, "Tracing enabled for actor id");
            }
        }
        Ok(Response::new(EnableTracingResponse {
            success: true,
            message: "Tracing enabled".to_string(),
        }))
    }

    async fn disable_tracing(
        &self,
        request: Request<DisableTracingRequest>,
    ) -> Result<Response<DisableTracingResponse>, Status> {
        let req = request.into_inner();
        let target =
            TracingTarget::try_from(req.target).unwrap_or(TracingTarget::TracingTargetUnspecified);
        match target {
            TracingTarget::TracingTargetAll | TracingTarget::TracingTargetUnspecified => {
                self.global_enabled.store(false, Ordering::Relaxed);
                self.enabled_types.clear();
                self.enabled_actors.clear();
                tracing::info!("Tracing disabled globally (all overrides cleared)");
            }
            TracingTarget::TracingTargetActorType => {
                if req.actor_type.is_empty() {
                    return Err(Status::invalid_argument(
                        "actor_type required for ACTOR_TYPE target",
                    ));
                }
                // Insert false rather than remove so that is_enabled() returns false even
                // when global_enabled is true (removal would fall through to global=true).
                self.enabled_types.insert(req.actor_type.clone(), false);
                tracing::info!(actor_type = %req.actor_type, "Tracing disabled for actor type");
            }
            TracingTarget::TracingTargetActorId => {
                if req.actor_id.is_empty() {
                    return Err(Status::invalid_argument(
                        "actor_id required for ACTOR_ID target",
                    ));
                }
                // Same reasoning as ACTOR_TYPE above.
                self.enabled_actors.insert(req.actor_id.clone(), false);
                tracing::info!(actor_id = %req.actor_id, "Tracing disabled for actor id");
            }
        }
        Ok(Response::new(DisableTracingResponse {
            success: true,
            message: "Tracing disabled".to_string(),
        }))
    }

    async fn get_tracing_status(
        &self,
        _request: Request<GetTracingStatusRequest>,
    ) -> Result<Response<GetTracingStatusResponse>, Status> {
        let mut entries: Vec<TracingEntry> = Vec::new();
        for r in self.enabled_types.iter() {
            entries.push(TracingEntry {
                target: TracingTarget::TracingTargetActorType as i32,
                value: r.key().clone(),
                enabled: *r.value(),
            });
        }
        for r in self.enabled_actors.iter() {
            entries.push(TracingEntry {
                target: TracingTarget::TracingTargetActorId as i32,
                value: r.key().clone(),
                enabled: *r.value(),
            });
        }
        Ok(Response::new(GetTracingStatusResponse {
            global_enabled: self.global_enabled.load(Ordering::Relaxed),
            entries,
        }))
    }
}
