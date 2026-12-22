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

//! The remote gRPC surface of the process groups: [`ProcessGroupServiceGrpc`] resolves the
//! caller's tenant from the request and delegates to the core service.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tonic::{Code, Request, Response, Status};
use tracing::Instrument;

use plexspaces_actor::actor_context::ProcessGroupService;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Empty;
use plexspaces_proto::processgroups::v1::{
    process_group_service_server::ProcessGroupService as ProcessGroupServiceTrait,
    CreateGroupRequest, CreateGroupResponse, DeleteGroupRequest, GetLocalMembersRequest,
    GetLocalMembersResponse, GetMembersRequest, GetMembersResponse, JoinGroupRequest,
    LeaveGroupRequest, ListGroupsRequest, ListGroupsResponse, ProcessGroup, ProcessGroupErrorCode,
    PublishToGroupRequest, PublishToGroupResponse,
};

use super::state::ProcessGroupServiceImpl;
use crate::ServiceLocatorImpl;
use plexspaces_actor::grpc_request_context::{authorize_embedded, authorized_request_context};
use plexspaces_actor::process_groups::{validate_group_name, ProcessGroupError};

/// gRPC wrapper for ProcessGroupServiceImpl
///
/// ## Authentication & Multi-Tenancy
///
/// This implementation follows the ActorService pattern for authentication:
/// - Uses `request_context_from_grpc_request` to extract tenant_id from auth token
/// - Validates tenant context before processing requests
/// - Ensures proper multi-tenant isolation
///
/// ## Design
///
/// Delegates all operations to the core ProcessGroupService trait implementation.
pub struct ProcessGroupServiceGrpc {
    /// Core implementation
    inner: Arc<ProcessGroupServiceImpl>,
    /// ServiceLocator for auth context extraction
    service_locator: Arc<ServiceLocatorImpl>,
}

impl ProcessGroupServiceGrpc {
    /// Create new gRPC service wrapper
    pub fn new(
        inner: Arc<ProcessGroupServiceImpl>,
        service_locator: Arc<ServiceLocatorImpl>,
    ) -> Self {
        ProcessGroupServiceGrpc {
            inner,
            service_locator,
        }
    }

    /// Extract RequestContext from gRPC request metadata
    ///
    /// Uses shared validation from `request_context_from_grpc_request` which:
    /// - Extracts tenant_id from x-tenant-id header (set by auth middleware)
    /// - Falls back to NodeConfig defaults if auth disabled
    /// - Validates tenant context for multi-tenancy
    ///
    /// Decision: the final namespace is authorized here, at the one place every method builds
    /// its context. The context layer leaves an EMPTY namespace to the services, so a restricted
    /// token without `x-namespace` is refused (`PermissionDenied`); a held `*`, an admin and a
    /// delegated node call pass. Rejected alternative: authorizing in each method.
    async fn extract_context(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        extensions: &tonic::codegen::http::Extensions,
    ) -> Result<RequestContext, Status> {
        let sl: Arc<dyn plexspaces_actor::ServiceLocator> = self.service_locator.clone();
        authorized_request_context(
            metadata,
            extensions,
            &HashMap::new(),
            &sl,
            plexspaces_actor::FallbackStatus::Unauthenticated,
            "Invalid request context: ",
        )
        .await
    }

    /// Refuses a request whose body names a namespace other than the context's.
    ///
    /// Decision: the scope of a group is the namespace of the authenticated context; the body
    /// field only echoes it. A differing value is rejected instead of ignored, so a client that
    /// believes it is working in another namespace learns that it is not. Rejected alternative:
    /// switching to the body namespace (it would need its own authorization and a second way to
    /// choose the scope).
    fn check_body_namespace(ctx: &RequestContext, body_namespace: &str) -> Result<(), Status> {
        if body_namespace.is_empty() || body_namespace == ctx.namespace() {
            return Ok(());
        }
        Err(Status::invalid_argument(
            "namespace in the request body differs from the request context namespace",
        ))
    }

    /// `InvalidArgument` unless `group_name` is a usable group name (see `validate_group_name`).
    ///
    /// The registry's key builders apply the same rule to every operation; this check runs first
    /// so that a bad name is a clean `InvalidArgument` before any other work, and
    /// `error_to_status` maps the registry's own refusal the same way.
    fn check_group_name(group_name: &str) -> Result<(), Status> {
        if group_name.is_empty() {
            return Err(Status::invalid_argument("group_name is required"));
        }
        validate_group_name(group_name).map_err(|e| Status::invalid_argument(e.to_string()))
    }

    /// Convert error to gRPC Status with appropriate codes
    ///
    /// Decision: the gRPC code comes from `ProcessGroupError::code()` of the boxed error (one
    /// match on the proto code), never from the wording of its message, and every text is
    /// fixed: the group name and the storage detail are not echoed to the caller. The storage
    /// and serialization details go to the log only. An error that is not a `ProcessGroupError`
    /// is `Internal` with a fixed text. The match has no wildcard arm, so a new code must be
    /// given a status here. Rejected alternative: matching on message substrings (a storage
    /// error that happened to contain "not found" became `NotFound`). See
    /// docs/detailed-design.md "Error codes".
    fn error_to_status(err: Box<dyn std::error::Error + Send + Sync>) -> Status {
        let Some(typed) = err.downcast_ref::<ProcessGroupError>() else {
            tracing::error!(error = %err, "process group operation failed with an untyped error");
            return Status::internal("process group operation failed");
        };
        let code = match typed.code() {
            ProcessGroupErrorCode::ProcessGroupErrorInvalidGroupName => Code::InvalidArgument,
            ProcessGroupErrorCode::ProcessGroupErrorGroupNotFound
            | ProcessGroupErrorCode::ProcessGroupErrorActorNotInGroup => Code::NotFound,
            ProcessGroupErrorCode::ProcessGroupErrorGroupAlreadyExists => Code::AlreadyExists,
            ProcessGroupErrorCode::ProcessGroupErrorPermissionDenied => Code::PermissionDenied,
            ProcessGroupErrorCode::ProcessGroupErrorShuttingDown => Code::Unavailable,
            ProcessGroupErrorCode::ProcessGroupErrorStorage
            | ProcessGroupErrorCode::ProcessGroupErrorSerialization => {
                tracing::error!(detail = %typed, "process group operation failed");
                Code::Internal
            }
            ProcessGroupErrorCode::ProcessGroupErrorUnspecified => {
                tracing::error!(error = %typed, "process group error without a code");
                Code::Internal
            }
        };
        Status::new(code, typed.client_message())
    }
}

#[async_trait]
impl ProcessGroupServiceTrait for ProcessGroupServiceGrpc {
    async fn create_group(
        &self,
        request: Request<CreateGroupRequest>,
    ) -> Result<Response<CreateGroupResponse>, Status> {
        let start_time = std::time::Instant::now();
        let (metadata, extensions, req) = request.into_parts();

        // Extract RequestContext from auth - tenant_id comes from auth token, not request body
        let ctx = self.extract_context(&metadata, &extensions).await?;

        // Validate required fields
        Self::check_group_name(&req.group_name)?;
        Self::check_body_namespace(&ctx, &req.namespace)?;

        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();

        // OBSERVABILITY: Start tracing span
        let span = tracing::span!(
            tracing::Level::INFO,
            "process_group_service.create_group",
            tenant_id = %tenant_id,
            namespace = %namespace,
            group_name = %req.group_name
        );
        // `in_scope`/`instrument`, never a held `enter()` guard: a guard across an await
        // attributes unrelated tasks' events to this span.
        span.in_scope(|| {
            tracing::debug!(
                %tenant_id,
                %namespace,
                group_name = %req.group_name,
                "[CREATE_GROUP] START"
            )
        });

        self.inner
            .create_group(&ctx, &req.group_name)
            .instrument(span)
            .await
            .map_err(Self::error_to_status)?;

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_process_group_service_create_duration_seconds")
            .record(duration.as_secs_f64());

        // Return created group
        let group = ProcessGroup {
            group_name: req.group_name,
            tenant_id,
            namespace,
            member_ids: vec![],
            member_count: 0,
            metadata: req.metadata,
            created_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
        };

        Ok(Response::new(CreateGroupResponse {
            request_id: req.request_id.clone(),
            group: Some(group),
        }))
    }

    async fn delete_group(
        &self,
        request: Request<DeleteGroupRequest>,
    ) -> Result<Response<Empty>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;

        self.inner
            .delete_group(&ctx, &req.group_name)
            .await
            .map_err(Self::error_to_status)?;

        Ok(Response::new(Empty {}))
    }

    async fn join_group(
        &self,
        request: Request<JoinGroupRequest>,
    ) -> Result<Response<Empty>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;
        if req.actor_id.is_empty() {
            return Err(Status::invalid_argument("actor_id is required"));
        }
        // The member id names an actor of its own namespace, which the caller must be able to
        // reach (a bare id names none).
        authorize_embedded(&ctx, &req.actor_id)?;

        self.inner
            .join_group(&ctx, &req.group_name, &req.actor_id, req.topics)
            .await
            .map_err(Self::error_to_status)?;

        Ok(Response::new(Empty {}))
    }

    async fn leave_group(
        &self,
        request: Request<LeaveGroupRequest>,
    ) -> Result<Response<Empty>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;
        if req.actor_id.is_empty() {
            return Err(Status::invalid_argument("actor_id is required"));
        }
        // The member id names an actor of its own namespace, which the caller must be able to
        // reach (a bare id names none).
        authorize_embedded(&ctx, &req.actor_id)?;

        self.inner
            .leave_group(&ctx, &req.group_name, &req.actor_id)
            .await
            .map_err(Self::error_to_status)?;

        Ok(Response::new(Empty {}))
    }

    async fn get_members(
        &self,
        request: Request<GetMembersRequest>,
    ) -> Result<Response<GetMembersResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;

        let members = self
            .inner
            .get_members(&ctx, &req.group_name)
            .await
            .map_err(Self::error_to_status)?;

        let total_count = members.len() as i32;

        Ok(Response::new(GetMembersResponse {
            request_id: req.request_id.clone(),
            member_ids: members,
            next_page_token: String::new(),
            total_count,
        }))
    }

    async fn get_local_members(
        &self,
        request: Request<GetLocalMembersRequest>,
    ) -> Result<Response<GetLocalMembersResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;

        let members = self
            .inner
            .get_local_members(&ctx, &req.group_name)
            .await
            .map_err(Self::error_to_status)?;

        let local_count = members.len() as i32;

        Ok(Response::new(GetLocalMembersResponse {
            request_id: req.request_id.clone(),
            member_ids: members,
            local_count,
        }))
    }

    async fn list_groups(
        &self,
        request: Request<ListGroupsRequest>,
    ) -> Result<Response<ListGroupsResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;
        Self::check_body_namespace(&ctx, &req.namespace)?;

        let group_names = self
            .inner
            .list_groups(&ctx)
            .await
            .map_err(Self::error_to_status)?;

        // Filter by pattern if provided
        let filtered_names: Vec<String> = if req.name_pattern.is_empty() {
            group_names
        } else {
            if req.name_pattern.len() > MAX_NAME_PATTERN_LEN {
                return Err(Status::invalid_argument(format!(
                    "name_pattern is at most {MAX_NAME_PATTERN_LEN} bytes"
                )));
            }
            group_names
                .into_iter()
                .filter(|name| glob_matches(&req.name_pattern, name))
                .collect()
        };

        let total_count = filtered_names.len() as i32;
        let tenant_id = ctx.tenant_id().to_string();
        let namespace = ctx.namespace().to_string();

        let groups: Vec<ProcessGroup> = filtered_names
            .into_iter()
            .map(|name| ProcessGroup {
                group_name: name,
                tenant_id: tenant_id.clone(),
                namespace: namespace.clone(),
                member_ids: vec![],
                member_count: 0,
                metadata: None,
                created_at: None,
            })
            .collect();

        Ok(Response::new(ListGroupsResponse {
            request_id: req.request_id.clone(),
            groups,
            next_page_token: String::new(),
            total_count,
        }))
    }

    async fn publish_to_group(
        &self,
        request: Request<PublishToGroupRequest>,
    ) -> Result<Response<PublishToGroupResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();

        let ctx = self.extract_context(&metadata, &extensions).await?;

        Self::check_group_name(&req.group_name)?;
        let Some(message) = req.message else {
            return Err(Status::invalid_argument("message is required"));
        };

        let topic = if req.topic.is_empty() {
            None
        } else {
            Some(req.topic.as_str())
        };

        let outcome = self
            .inner
            .publish_to_group(&ctx, &req.group_name, topic, message)
            .await
            .map_err(Self::error_to_status)?;

        Ok(Response::new(PublishToGroupResponse {
            request_id: req.request_id.clone(),
            recipients_count: outcome.delivered,
            failures_count: outcome.failed,
            recipients_per_node: HashMap::new(),
        }))
    }
}

/// Longest `name_pattern` of a ListGroups request.
const MAX_NAME_PATTERN_LEN: usize = 255;

/// Whether `name` matches `pattern`, where `*` stands for any run of characters (possibly none)
/// and everything else matches itself. Not a regular expression: a caller's pattern never costs
/// a regex compile, and `(` or `.` are plain characters.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    // Iterative match with one backtrack point per `*`: linear in practice, no recursion.
    let (mut p, mut n, mut star, mut mark) = (0, 0, None, 0);
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = n;
            p += 1;
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some(s) = star {
            mark += 1;
            n = mark;
            p = s + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_glob_matches_with_star_only() {
        use super::glob_matches as m;
        assert!(m("*", "anything") && m("*", ""));
        assert!(m("web-*", "web-1") && !m("web-*", "api-1"));
        assert!(m("*-prod", "a-prod") && m("a*c", "abc") && m("a*c", "ac") && !m("a*c", "ab"));
        assert!(
            m("a.c", "a.c") && !m("a.c", "abc"),
            "a dot is a dot, not a wildcard"
        );
        assert!(m("a(", "a("), "a bracket is a plain character");
        assert!(m("*a*b*", "xaybz") && !m("*a*b*", "xbya"));
    }

    use super::*;

    fn status_of(error: impl std::error::Error + Send + Sync + 'static) -> Status {
        ProcessGroupServiceGrpc::error_to_status(Box::new(error))
    }

    #[test]
    fn the_registrys_typed_name_refusal_is_invalid_argument_whatever_its_wording() {
        let refusal = ProcessGroupError::InvalidGroupName("reworded".to_string());
        assert_eq!(status_of(refusal).code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn a_message_that_merely_looks_like_the_refusal_is_not_one() {
        let lookalike = std::io::Error::other("Invalid group name: something else");
        assert_eq!(status_of(lookalike).code(), tonic::Code::Internal);
    }

    #[test]
    fn every_variant_maps_by_type_to_its_code() {
        use plexspaces_actor::ActorId;
        use plexspaces_grpc_middleware::http_status::http_status_of_code;
        use ProcessGroupErrorCode::*;
        let cases = [
            (
                ProcessGroupError::GroupNotFound("g".into()),
                ProcessGroupErrorGroupNotFound,
                Code::NotFound,
                404,
            ),
            (
                ProcessGroupError::GroupAlreadyExists("g".into()),
                ProcessGroupErrorGroupAlreadyExists,
                Code::AlreadyExists,
                409,
            ),
            (
                ProcessGroupError::ActorNotInGroup {
                    group_name: "g".into(),
                    actor_id: ActorId::from_canonical("actor//a::ns@n1").unwrap(),
                },
                ProcessGroupErrorActorNotInGroup,
                Code::NotFound,
                404,
            ),
            (
                ProcessGroupError::StorageError("x".into()),
                ProcessGroupErrorStorage,
                Code::Internal,
                500,
            ),
            (
                ProcessGroupError::SerializationError("x".into()),
                ProcessGroupErrorSerialization,
                Code::Internal,
                500,
            ),
            (
                ProcessGroupError::PermissionDenied("x".into()),
                ProcessGroupErrorPermissionDenied,
                Code::PermissionDenied,
                403,
            ),
            (
                ProcessGroupError::InvalidGroupName("x".into()),
                ProcessGroupErrorInvalidGroupName,
                Code::InvalidArgument,
                400,
            ),
            (
                ProcessGroupError::ShuttingDown,
                ProcessGroupErrorShuttingDown,
                Code::Unavailable,
                503,
            ),
        ];
        for (error, proto_code, code, http) in cases {
            let label = format!("{error:?}");
            assert_eq!(error.code(), proto_code, "{label}");
            let status = status_of(error);
            assert_eq!(status.code(), code, "{label}");
            assert_eq!(http_status_of_code(status.code()).as_u16(), http, "{label}");
        }
    }

    #[test]
    fn storage_and_serialization_details_are_not_echoed_to_the_caller() {
        for error in [
            ProcessGroupError::StorageError("secret-path not found".into()),
            ProcessGroupError::SerializationError("secret-field already exists".into()),
        ] {
            let status = status_of(error);
            assert_eq!(status.code(), tonic::Code::Internal);
            assert!(!status.message().contains("secret"), "{}", status.message());
        }
    }

    #[test]
    fn a_storage_error_whose_text_looks_like_another_kind_stays_internal() {
        let status = status_of(ProcessGroupError::StorageError("group not found".into()));
        assert_eq!(status.code(), tonic::Code::Internal);
    }

    #[test]
    fn an_untyped_error_is_internal_with_a_fixed_text() {
        let status = status_of(std::io::Error::other("permission denied: secret"));
        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(!status.message().contains("secret"));
    }
}
