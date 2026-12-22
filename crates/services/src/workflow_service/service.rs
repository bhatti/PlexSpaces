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

//! [`WorkflowServiceImpl`]: the shared state and request helpers of the workflow RPCs.

use plexspaces_actor::ServiceLocator as ServiceLocatorTrait;
use plexspaces_common::{RequestContext, MAX_PAGE_SIZE};
use plexspaces_workflow::storage::{CursorPageRequest, WorkflowStorage};
use plexspaces_workflow::types::*;
use plexspaces_workflow::{RunnerError, WorkflowRunner};
use std::sync::Arc;
use tonic::{Request, Status};

/// Orders definition versions like semantic versions.
///
/// Dot-separated segments compare from the left, numeric segments by value (`1.10` is above
/// `1.9`) and other segments as text; a numeric segment is below a text one, and a version
/// that continues an equal prefix is above it. A pre-release tag after the first `-` ranks
/// the version below the same version without one (`1.0-beta` is below `1.0`) and compares
/// by the same rule when both have one; build metadata after `+` is ignored.
pub(super) fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ((a_core, a_tag), (b_core, b_tag)) = (split_prerelease(a), split_prerelease(b));
    segments_order(a_core, b_core).then_with(|| match (a_tag, b_tag) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a_tag), Some(b_tag)) => segments_order(a_tag, b_tag),
    })
}

/// A version without build metadata, split into its release part and its pre-release tag.
fn split_prerelease(version: &str) -> (&str, Option<&str>) {
    let version = version.split('+').next().unwrap_or(version);
    match version.split_once('-') {
        Some((release, tag)) => (release, Some(tag)),
        None => (version, None),
    }
}

/// Orders dot-separated segments from the left; see [`version_order`].
fn segments_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let segment_order = |x: &str, y: &str| match (x.parse::<u64>(), y.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => x.cmp(y),
    };
    let (mut a_segments, mut b_segments) = (a.split('.'), b.split('.'));
    loop {
        match (a_segments.next(), b_segments.next()) {
            (Some(x), Some(y)) => match segment_order(x, y) {
                Ordering::Equal => continue,
                other => return other,
            },
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Workflow Service gRPC implementation
pub struct WorkflowServiceImpl {
    /// Workflow storage for definitions and execution metadata (the runner's storage)
    pub(super) storage: Arc<dyn WorkflowStorage>,
    /// The node's workflow runner: `StartExecution` and `CancelExecution` go through it, so a
    /// started execution is owned, heartbeated, recovered and released by the node.
    ///
    /// Design decision: the service takes the runner by constructor and `StartExecution` returns
    /// the execution id at once with the execution RUNNING instead of blocking until it ended
    /// (the service is not mounted, so no client depends on blocking). Rejected: a second way to
    /// run executions inside the service.
    pub(super) runner: WorkflowRunner,
    /// Service locator for request context extraction
    service_locator: Arc<dyn ServiceLocatorTrait>,
}

impl WorkflowServiceImpl {
    /// Create new WorkflowService implementation over the storage and runner of the node
    pub fn new(runner: WorkflowRunner, service_locator: Arc<dyn ServiceLocatorTrait>) -> Self {
        Self {
            storage: runner.storage().clone(),
            runner,
            service_locator,
        }
    }

    /// Convert a runner error to a gRPC status: a runner that is shutting down is `UNAVAILABLE`
    /// (retry on another node), one at its limit is `RESOURCE_EXHAUSTED`.
    pub(super) fn runner_error_to_status(error: RunnerError) -> Status {
        Self::workflow_error_to_status(error.into_workflow_error())
    }

    /// Extract RequestContext from gRPC request metadata
    pub(super) async fn ctx_from_request<T>(
        &self,
        request: &Request<T>,
    ) -> Result<RequestContext, Status> {
        // The one chokepoint of every RPC: definitions and executions live in the context's
        // namespace alone, so an empty one (a restricted token that sent no `x-namespace`) is
        // refused here.
        plexspaces_actor::grpc_request_context::authorized_request_context(
            request.metadata(),
            request.extensions(),
            &std::collections::HashMap::new(),
            &self.service_locator,
            plexspaces_actor::FallbackStatus::InvalidArgument,
            "Invalid request context: ",
        )
        .await
    }

    /// The version a request names: `version` itself, or for an empty one the highest version of
    /// definition `id` in the caller's tenant and namespace (see [`version_order`]).
    ///
    /// # Errors
    /// NotFound if `version` is empty and the scope has no definition `id`.
    pub(super) async fn resolve_version(
        &self,
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<String, Status> {
        if !version.is_empty() {
            return Ok(version.to_string());
        }
        // The storage lists versions in byte order, which is not version order (`1.10` sorts
        // below `1.9`), so the highest is found by reading every page of the one definition's
        // versions and keeping the best so far: constant memory, bounded pages. Decision: no
        // dedicated "latest version" storage method (a follow-up decision in the tracker).
        let mut latest: Option<String> = None;
        let mut request = CursorPageRequest::first(MAX_PAGE_SIZE);
        loop {
            let page = self
                .storage
                .list_definition_versions(ctx, id, request)
                .await
                .map_err(Self::workflow_error_to_status)?;
            for version in page.items {
                if latest
                    .as_ref()
                    .map_or(true, |best| version_order(&version, best).is_ge())
                {
                    latest = Some(version);
                }
            }
            match CursorPageRequest::following(MAX_PAGE_SIZE, page.next) {
                Some(next) => request = next,
                None => break,
            }
        }
        latest.ok_or_else(|| Status::not_found(format!("Definition {} not found", id)))
    }

    /// The storage page request for a client's `page_size` and `page_token`: the size is
    /// clamped (0 is the default, above the maximum is the maximum) and a negative size is
    /// `INVALID_ARGUMENT`. A bad token is reported by the storage call as `INVALID_ARGUMENT` too.
    pub(super) fn page_request(
        page_size: i32,
        page_token: &str,
    ) -> Result<CursorPageRequest, Status> {
        CursorPageRequest::from_client(page_size, page_token)
            .map_err(|error| Status::invalid_argument(error.to_string()))
    }

    /// Convert WorkflowError to gRPC Status
    pub(super) fn workflow_error_to_status(error: WorkflowError) -> Status {
        match error {
            WorkflowError::Storage(msg) => {
                crate::internal_failure::internal_failure("workflow storage", &msg)
            }
            // Transient backend condition: clients retry UNAVAILABLE with backoff.
            error @ WorkflowError::StorageUnavailable(_) => Status::unavailable(error.to_string()),
            WorkflowError::Serialization(msg) => {
                Status::invalid_argument(format!("Serialization error: {}", msg))
            }
            WorkflowError::NotFound(msg) => Status::not_found(msg),
            WorkflowError::InvalidDefinition(msg) => {
                Status::invalid_argument(format!("Invalid definition: {}", msg))
            }
            WorkflowError::Execution(msg) => {
                crate::internal_failure::internal_failure("workflow execution", &msg)
            }
            WorkflowError::ConcurrentUpdate(msg) => {
                Status::failed_precondition(format!("Concurrent update: {}", msg))
            }
            WorkflowError::PermissionDenied => Status::permission_denied("Permission denied"),
            // Retry on another node / back off
            error @ WorkflowError::ShuttingDown => Status::unavailable(error.to_string()),
            error @ WorkflowError::AtCapacity(_) => Status::resource_exhausted(error.to_string()),
        }
    }
}
