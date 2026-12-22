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

//! Background tasks: durable, framework-run work on elastic-pool workers.
//!
//! # Purpose
//! A caller submits a unit of work (a method name and a payload) to a configured queue and gets a
//! task id back; the framework owns the worker lifecycle (checkout from the queue's pool, run,
//! check in, retry with backoff, record the result). The caller never spawns or supervises an
//! actor.
//!
//! # Architecture Context
//! The traits live here so the gRPC service and the WASM host can depend on them while the
//! implementation lives in `plexspaces-elastic-pool` (beside the pools it draws workers from).
//!
//! # Delivery contract
//! At least once: a claim can lapse while a task runs (a slow worker, a crash), and the task is
//! then run again. Tasks must be idempotent, or carry an `idempotency_key` the worker honours.
//!
//! # Limits
//! A RUNNING task cannot be cancelled (the actor model has no cancellation contract), and
//! `TaskSpec.priority` is accepted and recorded but does not reorder a queue (channels are FIFO).

use async_trait::async_trait;
use plexspaces_proto::tasks::v1::{TaskRecord, TaskServiceErrorCode, TaskSpec, TaskStatus};
use std::time::Duration;

use crate::RequestContext;

/// Why a task call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskServiceError {
    /// No task with this id in the caller's scope.
    #[error("task not found")]
    NotFound,
    /// The queue is not configured on this node.
    #[error("unknown task queue: {0}")]
    QueueNotFound(String),
    /// The queue holds too many pending tasks for this scope.
    #[error("task queue is full")]
    QueueFull,
    /// The spec is invalid (empty method, oversize payload, past deadline, ...).
    #[error("invalid task spec: {0}")]
    InvalidSpec(String),
    /// The task is running or already finished and cannot be cancelled.
    #[error("task already running or finished")]
    AlreadyFinished,
    /// The scope exceeded its task quota.
    #[error("task quota exceeded: {0}")]
    QuotaExceeded(String),
    /// The key-value store holding task records is unavailable.
    #[error("task store unavailable: {0}")]
    StoreUnavailable(String),
    /// The queue backend failed (detail is logged where it happened).
    #[error("task backend error: {0}")]
    Backend(String),
}

impl TaskServiceError {
    /// The proto code of this error.
    pub fn code(&self) -> TaskServiceErrorCode {
        match self {
            Self::NotFound => TaskServiceErrorCode::TaskServiceErrorCodeNotFound,
            Self::QueueNotFound(_) => TaskServiceErrorCode::TaskServiceErrorCodeQueueNotFound,
            Self::QueueFull => TaskServiceErrorCode::TaskServiceErrorCodeQueueFull,
            Self::InvalidSpec(_) => TaskServiceErrorCode::TaskServiceErrorCodeInvalidSpec,
            Self::AlreadyFinished => TaskServiceErrorCode::TaskServiceErrorCodeAlreadyFinished,
            Self::QuotaExceeded(_) => TaskServiceErrorCode::TaskServiceErrorCodeQuotaExceeded,
            Self::StoreUnavailable(_) => TaskServiceErrorCode::TaskServiceErrorCodeStoreUnavailable,
            Self::Backend(_) => TaskServiceErrorCode::TaskServiceErrorCodeBackend,
        }
    }
}

/// Runs one task on a checked-out worker actor.
///
/// Implemented by the node over the actor registry (`ask` with the spec's method and payload);
/// injected into the task service so the elastic-pool crate does not depend on the actor crate.
#[async_trait]
pub trait TaskWorkerClient: Send + Sync {
    /// Ask worker `actor_id` to run `spec` in `ctx`'s scope and return its reply payload. Any
    /// error makes the attempt fail (retried per the retry policy).
    async fn run(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        spec: &TaskSpec,
        timeout: Duration,
    ) -> Result<Vec<u8>, String>;
}

/// The node's background task service.
#[async_trait]
pub trait BackgroundTaskService: Send + Sync {
    /// Enqueue `spec` for the caller's scope and return the task id. With an `idempotency_key`
    /// that was already submitted to the same queue, returns the existing task id.
    async fn submit(
        &self,
        ctx: &RequestContext,
        spec: TaskSpec,
    ) -> Result<String, TaskServiceError>;

    /// The task's record. A task of another scope is `NotFound`.
    async fn get(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskRecord, TaskServiceError>;

    /// Cancel a PENDING task: it is never started. Returns the resulting status.
    async fn cancel(
        &self,
        ctx: &RequestContext,
        task_id: &str,
    ) -> Result<TaskStatus, TaskServiceError>;

    /// The caller's tasks in task-id order, optionally of one status. Returns the page and whether
    /// more follow it.
    async fn list(
        &self,
        ctx: &RequestContext,
        offset: usize,
        limit: usize,
        status: Option<TaskStatus>,
    ) -> Result<(Vec<TaskRecord>, bool), TaskServiceError>;

    /// Stop every worker loop, letting running tasks finish within `timeout`. A later `submit` is
    /// refused.
    async fn shutdown(&self, timeout: Duration);
}
